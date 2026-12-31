// SPDX-License-Identifier: Apache-2.0

package client

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
)

const memoryHotplugURL = "http://localhost/hotplug/memory"

// MemoryHotplugStatus distinguishes the guest's plugged memory from the target
// requested through PATCH. All sizes describe the region, not boot memory.
type MemoryHotplugStatus struct {
	TotalSizeMiB     uint32
	SlotSizeMiB      uint32
	BlockSizeMiB     uint32
	PluggedSizeMiB   uint32
	RequestedSizeMiB uint32
}

// GetMemoryHotplug reads the device state over the caller's local transport.
func GetMemoryHotplug(ctx context.Context, hc *http.Client) (MemoryHotplugStatus, error) {
	var status MemoryHotplugStatus
	resp, err := doMemoryHotplug(ctx, hc, http.MethodGet, nil, http.StatusOK)
	if err != nil {
		return status, err
	}
	defer resp.Body.Close()

	var body struct {
		TotalSizeMiB     *uint32 `json:"total_size_mib"`
		SlotSizeMiB      *uint32 `json:"slot_size_mib"`
		BlockSizeMiB     *uint32 `json:"block_size_mib"`
		PluggedSizeMiB   *uint32 `json:"plugged_size_mib"`
		RequestedSizeMiB *uint32 `json:"requested_size_mib"`
	}
	const maxStatusBytes = 4096
	data, err := io.ReadAll(io.LimitReader(resp.Body, maxStatusBytes+1))
	if err != nil {
		return status, fmt.Errorf("read Firecracker memory hotplug status: %w", err)
	}
	if len(data) > maxStatusBytes {
		return status, fmt.Errorf("Firecracker memory hotplug status exceeds %d bytes", maxStatusBytes)
	}
	if err := json.Unmarshal(data, &body); err != nil {
		return status, fmt.Errorf("decode Firecracker memory hotplug status: %w", err)
	}
	for _, field := range []struct {
		name  string
		value *uint32
		dest  *uint32
	}{
		{"total_size_mib", body.TotalSizeMiB, &status.TotalSizeMiB},
		{"slot_size_mib", body.SlotSizeMiB, &status.SlotSizeMiB},
		{"block_size_mib", body.BlockSizeMiB, &status.BlockSizeMiB},
		{"plugged_size_mib", body.PluggedSizeMiB, &status.PluggedSizeMiB},
		{"requested_size_mib", body.RequestedSizeMiB, &status.RequestedSizeMiB},
	} {
		if field.value == nil {
			return MemoryHotplugStatus{}, fmt.Errorf("Firecracker memory hotplug status missing %s", field.name)
		}
		*field.dest = *field.value
	}
	return status, nil
}

// PatchMemoryHotplug sets the target size. A successful response only confirms
// acceptance; the guest may not yet have plugged the requested memory.
func PatchMemoryHotplug(ctx context.Context, hc *http.Client, requested uint32) error {
	body := fmt.Appendf(nil, `{"requested_size_mib":%d}`, requested)
	resp, err := doMemoryHotplug(ctx, hc, http.MethodPatch, body, http.StatusNoContent)
	if err != nil {
		return err
	}
	return resp.Body.Close()
}

func doMemoryHotplug(ctx context.Context, hc *http.Client, method string, body []byte, wantStatus int) (*http.Response, error) {
	req, err := http.NewRequestWithContext(ctx, method, memoryHotplugURL, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	if len(body) > 0 {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := hc.Do(req)
	if err != nil {
		return nil, fmt.Errorf("Firecracker %s %s: %w", method, req.URL.Path, err)
	}
	if resp.StatusCode != wantStatus {
		defer resp.Body.Close()
		return nil, fmt.Errorf("Firecracker %s %s: HTTP %d, expected %d", method, req.URL.Path, resp.StatusCode, wantStatus)
	}
	return resp, nil
}
