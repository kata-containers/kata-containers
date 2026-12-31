// SPDX-License-Identifier: Apache-2.0

package models

// MemoryHotplugConfig configures the virtio-mem region before boot. Firecracker
// defaults to 128 MiB slots and 2 MiB blocks when those fields are omitted.
type MemoryHotplugConfig struct {
	TotalSizeMiB uint32 `json:"total_size_mib"`
}
