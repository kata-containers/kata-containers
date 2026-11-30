//go:build linux

// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"fmt"
	"math"
	"net"
	"net/http"
	"sync"
	"sync/atomic"
	"time"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/firecracker/client"
)

const (
	fcMemorySlotMiB  = 128
	fcMemoryBlockMiB = 2
	fcMemoryPoll     = 50 * time.Millisecond
	fcMemoryTimeout  = 10 * time.Second
)

// One caller at a time may read/modify the VMM target. The gate also lets a
// waiting resize respect its own deadline without blocking readers of the cache.
type fcMemoryHotplug struct {
	once    sync.Once
	gate    chan struct{}
	plugged atomic.Uint32
	reload  atomic.Bool
}

func (m *fcMemoryHotplug) lock(ctx context.Context) error {
	m.once.Do(func() { m.gate = make(chan struct{}, 1) })
	select {
	case <-ctx.Done():
		return ctx.Err()
	case m.gate <- struct{}{}:
		return nil
	}
}

func (m *fcMemoryHotplug) unlock() { <-m.gate }

func (fc *firecracker) memoryHotplugSnapshotError() error {
	return fmt.Errorf("Firecracker sandbox %q: snapshot is not supported with virtio-mem enabled", fc.id)
}

func (fc *firecracker) memoryHotplugRegion(boot uint32) (uint32, error) {
	max := fc.config.DefaultMaxMemorySize
	if max > math.MaxUint32 || max < uint64(boot)+fcMemorySlotMiB {
		return 0, fmt.Errorf("Firecracker sandbox %q memory-hotplug configuration: boot %d MiB, max %d MiB; require at least one %d MiB slot above boot and a uint32 maximum", fc.id, boot, max, fcMemorySlotMiB)
	}
	return uint32(max-uint64(boot)) / fcMemorySlotMiB * fcMemorySlotMiB, nil
}

func (fc *firecracker) socketTransport() *http.Transport {
	path := fc.socketPath
	return &http.Transport{
		DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
			return (&net.Dialer{}).DialContext(ctx, "unix", path)
		},
	}
}

func (fc *firecracker) memoryHotplugClient() *http.Client {
	return &http.Client{
		Transport:     fc.socketTransport(),
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}
}

func (fc *firecracker) readMemoryHotplug(ctx context.Context, hc *http.Client, region uint32) (client.MemoryHotplugStatus, error) {
	status, err := client.GetMemoryHotplug(ctx, hc)
	if err != nil {
		return status, err
	}
	if status.TotalSizeMiB != region || status.SlotSizeMiB != fcMemorySlotMiB || status.BlockSizeMiB != fcMemoryBlockMiB {
		return status, fmt.Errorf("memory-hotplug region/slot/block = %d/%d/%d MiB, expected %d/%d/%d MiB", status.TotalSizeMiB, status.SlotSizeMiB, status.BlockSizeMiB, region, fcMemorySlotMiB, fcMemoryBlockMiB)
	}
	if status.PluggedSizeMiB > region || status.RequestedSizeMiB > region || status.PluggedSizeMiB%fcMemoryBlockMiB != 0 || status.RequestedSizeMiB%fcMemoryBlockMiB != 0 {
		return status, fmt.Errorf("invalid memory-hotplug status: plugged/requested %d/%d MiB for a %d MiB region", status.PluggedSizeMiB, status.RequestedSizeMiB, region)
	}
	fc.memoryHotplug.plugged.Store(status.PluggedSizeMiB)
	fc.memoryHotplug.reload.Store(false)
	return status, nil
}

func (fc *firecracker) checkMemoryHotplug(ctx context.Context) error {
	region, err := fc.memoryHotplugRegion(fc.config.MemorySize)
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(ctx, fcMemoryTimeout)
	defer cancel()
	hc := fc.memoryHotplugClient()
	defer hc.CloseIdleConnections()
	_, err = fc.readMemoryHotplug(ctx, hc, region)
	return err
}

func (fc *firecracker) GetTotalMemoryMB(ctx context.Context) uint32 {
	boot := fc.config.MemorySize
	if !fc.config.VirtioMem {
		return boot
	}
	// Reload state lazily, after CreateVM has restored the config and socket path.
	// Reload itself must not require a live API: stop/delete also reload state.
	if fc.memoryHotplug.reload.Load() {
		ctx, cancel := context.WithTimeout(ctx, fcMemoryTimeout)
		defer cancel()
		if err := fc.memoryHotplug.lock(ctx); err == nil {
			defer fc.memoryHotplug.unlock()
			if fc.memoryHotplug.reload.Load() {
				if err := fc.checkMemoryHotplug(ctx); err != nil {
					fc.Logger().WithField("sandbox_id", fc.id).WithError(err).Warn("could not refresh Firecracker memory-hotplug accounting")
				}
			}
		}
	}
	return boot + fc.memoryHotplug.plugged.Load()
}

func (fc *firecracker) ResizeMemory(ctx context.Context, reqMemMB uint32, _ uint32, _ bool) (uint32, MemoryDevice, error) {
	if !fc.config.VirtioMem {
		return 0, MemoryDevice{}, nil
	}
	boot := fc.config.MemorySize
	region, err := fc.memoryHotplugRegion(boot)
	if err != nil {
		return boot, MemoryDevice{}, err
	}
	memoryError := func(phase string, err error) (uint32, MemoryDevice, error) {
		actual := boot + fc.memoryHotplug.plugged.Load()
		return actual, MemoryDevice{}, fmt.Errorf("Firecracker sandbox %q memory-hotplug %s: target %d MiB, last observed %d MiB, effective max %d MiB: %w", fc.id, phase, reqMemMB, actual, boot+region, err)
	}
	if reqMemMB > boot+region {
		return memoryError("configuration", fmt.Errorf("target exceeds available memory-hotplug region"))
	}
	var target uint32
	if reqMemMB > boot {
		delta := reqMemMB - boot
		target = (delta + fcMemoryBlockMiB - 1) / fcMemoryBlockMiB * fcMemoryBlockMiB
	}

	ctx, cancel := context.WithTimeout(ctx, fcMemoryTimeout)
	defer cancel()
	if err := fc.memoryHotplug.lock(ctx); err != nil {
		return memoryError("waiting for another resize", err)
	}
	defer fc.memoryHotplug.unlock()
	hc := fc.memoryHotplugClient()
	defer hc.CloseIdleConnections()
	status, err := fc.readMemoryHotplug(ctx, hc, region)
	if err != nil {
		return memoryError("reading status", err)
	}
	if status.PluggedSizeMiB >= target {
		return boot + status.PluggedSizeMiB, MemoryDevice{}, nil
	}
	// A previous PATCH can complete after its caller times out. Never send a
	// smaller request: wait for this caller's target without cancelling growth.
	if target > status.RequestedSizeMiB {
		if err := client.PatchMemoryHotplug(ctx, hc, target); err != nil {
			return memoryError("requesting growth", err)
		}
	}

	ticker := time.NewTicker(fcMemoryPoll)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return memoryError("waiting for guest", ctx.Err())
		case <-ticker.C:
			status, err := fc.readMemoryHotplug(ctx, hc, region)
			if err != nil {
				return memoryError("polling guest", err)
			}
			if status.PluggedSizeMiB >= target {
				return boot + status.PluggedSizeMiB, MemoryDevice{}, nil
			}
		}
	}
}
