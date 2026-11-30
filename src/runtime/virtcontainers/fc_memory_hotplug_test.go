//go:build linux

// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	hv "github.com/kata-containers/kata-containers/src/runtime/pkg/hypervisors"
	persistapi "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/persist/api"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	specs "github.com/opencontainers/runtime-spec/specs-go"
)

func firecrackerMemoryTestVM(t *testing.T, handler http.HandlerFunc) *firecracker {
	t.Helper()
	socket := filepath.Join(t.TempDir(), "fc.sock")
	l, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	server := &http.Server{Handler: handler}
	go func() { _ = server.Serve(l) }()
	t.Cleanup(func() { _ = server.Close(); _ = l.Close() })
	return &firecracker{id: "memory-test", socketPath: socket, config: HypervisorConfig{
		VirtioMem: true, MemorySize: 512, DefaultMaxMemorySize: 16384,
	}}
}

func TestFirecrackerMemoryHotplugMachineConfig(t *testing.T) {
	for _, tt := range []struct {
		name         string
		boot, region uint32
		max          uint64
		enabled      bool
		wantError    bool
	}{
		{"512 MiB boot", 512, 15872, 16384, true, false},
		{"4096 MiB boot", 4096, 12288, 16384, true, false},
		{"floor to slot", 513, 15872, 16400, true, false},
		{"boot exceeds cap", 512, 0, 511, true, true},
		{"smaller than one slot", 512, 0, 639, true, true},
		{"missing cap", 512, 0, 0, true, true},
		{"disabled", 512, 0, 0, false, false},
	} {
		t.Run(tt.name, func(t *testing.T) {
			fc := &firecracker{fcConfig: &types.FcConfig{}, config: HypervisorConfig{
				VirtioMem: tt.enabled, MemorySize: 256, DefaultMaxMemorySize: tt.max,
			}}
			err := fc.fcSetVMBaseConfig(context.Background(), int64(tt.boot), 2, false, "")
			if tt.wantError {
				if err == nil || !strings.Contains(err.Error(), "memory-hotplug") {
					t.Fatalf("invalid region should fail, got %v", err)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			cfg := fc.fcConfig.MemoryHotplug
			if tt.region == 0 && cfg != nil || tt.region != 0 && (cfg == nil || cfg.TotalSizeMiB != tt.region) {
				t.Fatalf("expected region %d, got %+v", tt.region, cfg)
			}
		})
	}
}

func TestFirecrackerMemoryHotplugLoadRefresh(t *testing.T) {
	fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet {
			t.Errorf("unexpected method on reload: %s", r.Method)
		}
		fmt.Fprint(w, `{"total_size_mib":15872,"slot_size_mib":128,"block_size_mib":2,"plugged_size_mib":4096,"requested_size_mib":8192}`)
	})
	fc.Load(hv.HypervisorState{Pid: 123})
	if got := fc.GetTotalMemoryMB(context.Background()); got != 4608 {
		t.Fatalf("reload must account plugged, not requested, memory; got %d", got)
	}
}

func TestFirecrackerMemoryHotplugSnapshotRejection(t *testing.T) {
	fc := &firecracker{
		config:     HypervisorConfig{VirtioMem: true, BootFromTemplate: true},
		jailerRoot: t.TempDir(), fcConfig: &types.FcConfig{},
	}
	for _, tt := range []struct {
		name string
		run  func() error
	}{
		{"boot template", func() error { return fc.StartVM(context.Background(), 1) }},
		{"save", fc.SaveVM},
		{"launch restore", func() error { return fc.StartVMForRestore(context.Background(), 1, "", "") }},
		{"restore", func() error { return fc.RestoreVM(context.Background(), true) }},
	} {
		t.Run(tt.name, func(t *testing.T) {
			if err := tt.run(); err == nil || !strings.Contains(err.Error(), "virtio-mem") {
				t.Fatalf("expected explicit snapshot rejection, got %v", err)
			}
		})
	}
}

func TestFirecrackerMemoryHotplugRestoreRejectsBeforeSetup(t *testing.T) {
	// The incomplete config would otherwise fail during sandbox initialization.
	// Restore must reject the incompatible mode before touching assets or network.
	_, err := createSandboxFromConfig(context.Background(), SandboxConfig{
		HypervisorType:   FirecrackerHypervisor,
		HypervisorConfig: HypervisorConfig{VirtioMem: true},
		RestoreConfig:    &VMRestoreConfig{},
	}, nil, nil)
	if err == nil || !strings.Contains(err.Error(), "snapshot is not supported with virtio-mem") {
		t.Fatalf("expected early restore rejection, got %v", err)
	}
}

func TestFirecrackerMemoryHotplugResize(t *testing.T) {
	for _, tt := range []struct {
		name                                  string
		target, pending, wantPatch, wantTotal uint32
		rejectPatch                           bool
	}{
		{"grow", 4608, 0, 4096, 4608, false},
		{"round up", 513, 0, 2, 514, false},
		{"keep higher pending target", 1024, 4096, 0, 1024, false},
		{"above cap", 16385, 0, 0, 0, false},
		{"patch failure", 4608, 0, 4096, 0, true},
	} {
		t.Run(tt.name, func(t *testing.T) {
			var requested, reads, patches atomic.Uint32
			requested.Store(tt.pending)
			fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Path != "/hotplug/memory" {
					t.Errorf("unexpected path: %s", r.URL.Path)
				}
				if r.Method == http.MethodPatch {
					patches.Add(1)
					var body struct {
						Size uint32 `json:"requested_size_mib"`
					}
					if err := json.NewDecoder(r.Body).Decode(&body); err != nil || body.Size != tt.wantPatch {
						t.Errorf("PATCH requested %d, want %d: %v", body.Size, tt.wantPatch, err)
					}
					if tt.rejectPatch {
						w.WriteHeader(400)
						return
					}
					requested.Store(body.Size)
					w.WriteHeader(204)
					return
				}
				var plugged uint32
				if reads.Add(1) >= 3 && tt.wantTotal != 0 {
					plugged = tt.wantTotal - 512
				}
				fmt.Fprintf(w, `{"total_size_mib":15872,"slot_size_mib":128,"block_size_mib":2,"plugged_size_mib":%d,"requested_size_mib":%d}`, plugged, requested.Load())
			})
			ctx, cancel := context.WithTimeout(context.Background(), time.Second)
			defer cancel()
			got, _, err := fc.ResizeMemory(ctx, tt.target, 128, false)
			if tt.wantTotal == 0 {
				if err == nil || fc.GetTotalMemoryMB(ctx) != 512 {
					t.Fatalf("expected failure with boot-only accounting, got %d, %v", got, err)
				}
			} else if err != nil || got != tt.wantTotal || fc.GetTotalMemoryMB(ctx) != tt.wantTotal || reads.Load() < 3 {
				t.Fatalf("expected verified total %d, got %d, cached %d, %d reads: %v", tt.wantTotal, got, fc.GetTotalMemoryMB(ctx), reads.Load(), err)
			}
			var wantPatches uint32
			if tt.wantPatch != 0 {
				wantPatches = 1
			}
			if patches.Load() != wantPatches {
				t.Fatalf("PATCH count: got %d, want %d", patches.Load(), wantPatches)
			}
		})
	}
}

func TestFirecrackerMemoryHotplugTimeoutAndRetry(t *testing.T) {
	var requested, patches atomic.Uint32
	fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPatch {
			patches.Add(1)
			requested.Store(4096)
			w.WriteHeader(204)
			return
		}
		fmt.Fprintf(w, `{"total_size_mib":15872,"slot_size_mib":128,"block_size_mib":2,"plugged_size_mib":0,"requested_size_mib":%d}`, requested.Load())
	})
	for _, size := range []uint32{4608, 1024} {
		ctx, cancel := context.WithTimeout(context.Background(), 200*time.Millisecond)
		_, _, err := fc.ResizeMemory(ctx, size, 0, false)
		cancel()
		if !errors.Is(err, context.DeadlineExceeded) || fc.GetTotalMemoryMB(ctx) != 512 {
			t.Fatalf("size %d: want timeout without accounting requested memory, got %v", size, err)
		}
	}
	if patches.Load() != 1 {
		t.Fatalf("expected only the first PATCH; got %d", patches.Load())
	}
}

func TestFirecrackerMemoryHotplugRejectsInvalidStatusAfterPatch(t *testing.T) {
	var patched atomic.Bool
	fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPatch {
			patched.Store(true)
			w.WriteHeader(http.StatusNoContent)
			return
		}
		if patched.Load() {
			// Large plugged value without a requested field is not evidence of growth.
			fmt.Fprint(w, `{"total_size_mib":15872,"slot_size_mib":128,"block_size_mib":2,"plugged_size_mib":4096}`)
			return
		}
		fmt.Fprint(w, `{"total_size_mib":15872,"slot_size_mib":128,"block_size_mib":2,"plugged_size_mib":0,"requested_size_mib":0}`)
	})
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	if _, _, err := fc.ResizeMemory(ctx, 4608, 0, false); err == nil || !patched.Load() || fc.GetTotalMemoryMB(ctx) != 512 {
		t.Fatalf("incomplete status must fail without accounting new memory: %v", err)
	}
}

func TestFirecrackerMemoryHotplugCancelsInFlightStatus(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet {
			t.Errorf("unexpected request: %s", r.Method)
		}
		cancel()
		select {
		case <-r.Context().Done():
		case <-time.After(time.Second):
			t.Error("socket request did not get canceled")
		}
	})
	if _, _, err := fc.ResizeMemory(ctx, 4608, 0, false); !errors.Is(err, context.Canceled) {
		t.Fatalf("expected in-flight request cancellation, got %v", err)
	}
}

func TestFirecrackerMemoryHotplugStartupCapabilityCheck(t *testing.T) {
	fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/hotplug/memory" || r.Method != http.MethodGet {
			t.Errorf("unexpected capability request: %s %s", r.Method, r.URL.Path)
		}
		http.Error(w, "memory region not configured", http.StatusBadRequest)
	})
	if err := fc.checkMemoryHotplug(context.Background()); err == nil || !strings.Contains(err.Error(), "400") {
		t.Fatalf("startup capability probe must fail when region is absent: %v", err)
	}
}

func TestFirecrackerMemoryHotplugResourceAboveCap(t *testing.T) {
	for _, cap := range []uint64{0, 16384} {
		t.Run(fmt.Sprintf("cap-%d", cap), func(t *testing.T) {
			var hits atomic.Uint32
			fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, _ *http.Request) {
				hits.Add(1)
				w.WriteHeader(http.StatusInternalServerError)
			})
			fc.config.DefaultMaxMemorySize = cap
			limit := int64(16384 << 20)
			s := &Sandbox{hypervisor: fc, agent: &mockAgent{}, config: &SandboxConfig{
				HypervisorType: FirecrackerHypervisor,
				Containers: []ContainerConfig{{Resources: specs.LinuxResources{
					Memory: &specs.LinuxMemory{Limit: &limit},
				}}},
			}}
			ctx, cancel := context.WithTimeout(context.Background(), time.Second)
			defer cancel()
			if err := s.updateResources(ctx); err == nil || !strings.Contains(err.Error(), "memory-hotplug configuration") || hits.Load() != 0 {
				t.Fatalf("invalid final target must fail without VMM requests: %v, %d hits", err, hits.Load())
			}
		})
	}
}

func TestFirecrackerMemoryHotplugDisabled(t *testing.T) {
	fc := &firecracker{config: HypervisorConfig{MemorySize: 512}, socketPath: "/not-a-socket"}
	got, device, err := fc.ResizeMemory(context.Background(), 4608, 0, false)
	if got != 0 || device != (MemoryDevice{}) || err != nil {
		t.Fatalf("disabled resize changed: %d %+v %v", got, device, err)
	}
}

func TestFirecrackerMemoryHotplugVersion(t *testing.T) {
	fc := &firecracker{}
	if err := fc.checkVersion("1.12.1"); err != nil {
		t.Fatal(err)
	}
	fc.config.VirtioMem = true
	if err := fc.checkVersion("1.12.1"); err == nil || !strings.Contains(err.Error(), "1.17.0") {
		t.Fatalf("expected version requirement, got %v", err)
	}
	if err := fc.checkVersion("1.17.0"); err != nil {
		t.Fatal(err)
	}
}

type memoryHotplugStartAgent struct {
	mockAgent
	t *testing.T
}

func (a *memoryHotplugStartAgent) startContainer(context.Context, *Sandbox, *Container) error {
	a.t.Fatal("guest start called before checking Firecracker memory")
	return nil
}

func TestFirecrackerMemoryHotplugChecksBeforeGuestStart(t *testing.T) {
	for _, state := range []types.StateString{types.StateReady, types.StateStopped} {
		t.Run(string(state), func(t *testing.T) {
			fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, _ *http.Request) {
				w.WriteHeader(http.StatusInternalServerError)
			})
			a := &memoryHotplugStartAgent{t: t}
			limit := int64(4096 << 20)
			s := &Sandbox{hypervisor: fc, agent: a, config: &SandboxConfig{
				HypervisorType: FirecrackerHypervisor,
				Containers: []ContainerConfig{{ID: "workload", Resources: specs.LinuxResources{
					Memory: &specs.LinuxMemory{Limit: &limit},
				}}},
			}}
			s.state.State = types.StateRunning
			c := &Container{id: "workload", sandbox: s, config: &s.config.Containers[0]}
			c.state.State = state
			s.containers = map[string]*Container{c.id: c}
			_, err := s.StartContainer(context.Background(), c.id)
			if err == nil || !strings.Contains(err.Error(), "target 4608 MiB") || c.state.State != state {
				t.Fatalf("must check full target before any guest start: err=%v, state=%s", err, c.state.State)
			}
		})
	}
}

func TestFirecrackerMemoryHotplugRejectedUpdateKeepsOldLimit(t *testing.T) {
	fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet {
			t.Errorf("unexpected VMM method: %s", r.Method)
		}
		fmt.Fprint(w, `{"total_size_mib":15872,"slot_size_mib":128,"block_size_mib":2,"plugged_size_mib":4096,"requested_size_mib":4096}`)
	})
	old, over := int64(1024<<20), int64(16384<<20)
	s := &Sandbox{hypervisor: fc, agent: &mockAgent{}, config: &SandboxConfig{
		HypervisorType: FirecrackerHypervisor,
		Containers: []ContainerConfig{{ID: "a", Resources: specs.LinuxResources{
			Memory: &specs.LinuxMemory{Limit: &old},
		}}},
	}}
	s.state.State = types.StateRunning
	c := &Container{id: "a", sandbox: s, config: &s.config.Containers[0]}
	c.state.State = types.StateRunning
	s.containers = map[string]*Container{c.id: c}
	err := s.UpdateContainer(context.Background(), c.id, specs.LinuxResources{Memory: &specs.LinuxMemory{Limit: &over}})
	if err == nil || !strings.Contains(err.Error(), "exceeds available") {
		t.Fatalf("over-cap update must fail: %v", err)
	}
	if got := *c.config.Resources.Memory.Limit; got != old {
		t.Errorf("rejected limit persisted: got %d want %d", got, old)
	}
	// Mirror the resource calculation for a subsequent create in this sandbox.
	s.config.Containers = append(s.config.Containers, ContainerConfig{ID: "b", Resources: specs.LinuxResources{
		Memory: &specs.LinuxMemory{Limit: &old},
	}})
	if err := s.updateResources(context.Background()); err != nil {
		t.Errorf("valid subsequent resource update failed: %v", err)
	}
}

type memoryHotplugUpdateAgent struct {
	mockAgent
	beforeReply func(*Sandbox) error
}

func (a *memoryHotplugUpdateAgent) updateContainer(_ context.Context, s *Sandbox, _ Container, _ specs.LinuxResources) error {
	return a.beforeReply(s)
}

func TestFirecrackerMemoryHotplugCommitsLimitOnlyAfterGuestUpdate(t *testing.T) {
	for _, guestErr := range []error{errors.New("guest rejected memory limit"), nil} {
		t.Run(fmt.Sprint(guestErr), func(t *testing.T) {
			old, next := int64(1024<<20), int64(4096<<20)
			var requested atomic.Uint32
			fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, r *http.Request) {
				if r.Method == http.MethodPatch {
					var body struct {
						Size uint32 `json:"requested_size_mib"`
					}
					if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
						t.Error(err)
						w.WriteHeader(http.StatusBadRequest)
						return
					}
					requested.Store(body.Size)
					w.WriteHeader(http.StatusNoContent)
					return
				}
				size := requested.Load()
				fmt.Fprintf(w, `{"total_size_mib":15872,"slot_size_mib":128,"block_size_mib":2,"plugged_size_mib":%d,"requested_size_mib":%d}`, size, size)
			})
			a := &memoryHotplugUpdateAgent{beforeReply: func(s *Sandbox) error {
				if actual := fc.GetTotalMemoryMB(context.Background()); actual != 4608 {
					t.Errorf("agent must see full capacity before update, got %d MiB", actual)
				}
				var snapshot persistapi.SandboxState
				s.dumpConfig(&snapshot)
				if got := *snapshot.Config.ContainerConfigs[0].Resources.Memory.Limit; got != old {
					t.Errorf("unacknowledged limit visible to persistence: got %d want %d", got, old)
				}
				return guestErr
			}}
			s := &Sandbox{hypervisor: fc, agent: a, config: &SandboxConfig{
				HypervisorType: FirecrackerHypervisor,
				Containers: []ContainerConfig{{ID: "a", Resources: specs.LinuxResources{
					Memory: &specs.LinuxMemory{Limit: &old},
				}}},
			}}
			s.state.State = types.StateRunning
			c := &Container{id: "a", sandbox: s, config: &s.config.Containers[0]}
			c.state.State = types.StateRunning
			s.containers = map[string]*Container{c.id: c}
			// Appending the next container moves the config slice off c.config's backing array.
			s.config.Containers = append(s.config.Containers, ContainerConfig{ID: "b"})
			err := c.update(context.Background(), specs.LinuxResources{Memory: &specs.LinuxMemory{Limit: &next}})
			if !errors.Is(err, guestErr) {
				t.Fatalf("update returned %v, want %v", err, guestErr)
			}
			want := old
			if guestErr == nil {
				want = next
			}
			if saved, current := *s.config.Containers[0].Resources.Memory.Limit, *c.config.Resources.Memory.Limit; saved != want || current != want {
				t.Errorf("sandbox/container limit = %d/%d, want both %d", saved, current, want)
			}
			if actual := fc.GetTotalMemoryMB(context.Background()); actual != 4608 {
				t.Errorf("guest rejection must not unplug RAM: got %d MiB", actual)
			}
		})
	}
}

func TestFirecrackerMemoryHotplugCountsHugepagesWithoutMemory(t *testing.T) {
	for _, limit := range []uint64{1024 << 20, 16384 << 20} {
		t.Run(fmt.Sprint(limit), func(t *testing.T) {
			s := &Sandbox{config: &SandboxConfig{Containers: []ContainerConfig{{Resources: specs.LinuxResources{
				HugepageLimits: []specs.LinuxHugepageLimit{{Pagesize: "2MB", Limit: limit}},
			}}}}}
			if got, _, _, err := s.calculateSandboxMemory(true); got != limit || err != nil {
				t.Fatalf("hugepage limit must count toward FC memory target: got %d, want %d, err %v", got, limit, err)
			}
		})
	}
}

func TestFirecrackerMemoryHotplugRejectsStaticManagementBeforeSetup(t *testing.T) {
	_, err := createSandboxFromConfig(context.Background(), SandboxConfig{
		HypervisorType: FirecrackerHypervisor, StaticResourceMgmt: true,
		HypervisorConfig: HypervisorConfig{VirtioMem: true},
	}, nil, nil)
	if err == nil || !strings.Contains(err.Error(), "static_sandbox_resource_mgmt = false") {
		t.Fatalf("expected explicit static management conflict: %v", err)
	}
}

func TestFirecrackerMemoryHotplugResourceOverflow(t *testing.T) {
	var hits atomic.Uint32
	fc := firecrackerMemoryTestVM(t, func(w http.ResponseWriter, _ *http.Request) {
		hits.Add(1)
		w.WriteHeader(500)
	})
	var limit int64 = 4096 << 20
	s := &Sandbox{hypervisor: fc, agent: &mockAgent{}, config: &SandboxConfig{HypervisorType: FirecrackerHypervisor,
		Containers: []ContainerConfig{{Resources: specs.LinuxResources{
			Memory:         &specs.LinuxMemory{Limit: &limit},
			HugepageLimits: []specs.LinuxHugepageLimit{{Pagesize: "2MB", Limit: ^uint64(0) - (4096 << 20) + 1}},
		}}},
	}}
	err := s.updateResources(context.Background())
	if err == nil || !strings.Contains(err.Error(), "memory target") || hits.Load() != 0 {
		t.Fatalf("overflow must fail before VMM or agent calls: %v, %d HTTP hits", err, hits.Load())
	}
}
