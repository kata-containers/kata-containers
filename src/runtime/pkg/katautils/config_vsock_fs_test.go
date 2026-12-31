// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0

package katautils

import (
	"fmt"
	"os"
	"path/filepath"
	"testing"
)

func TestVsockFSConfigurationWithoutPaths(t *testing.T) {
	root := t.TempDir()
	for _, name := range []string{"firecracker", "jailer", "kernel", "image"} {
		if err := os.WriteFile(filepath.Join(root, name), []byte("fixture"), 0600); err != nil {
			t.Fatal(err)
		}
	}
	configPath := filepath.Join(root, "configuration.toml")
	configText := fmt.Sprintf(`[hypervisor.firecracker]
path = %q
jailer_path = %q
kernel = %q
image = %q
block_device_driver = "virtio-mmio"
vsock_fs_daemon = "/opt/kata/diod"
[runtime]
kubelet_root_dir = "/custom/kubelet"
`, filepath.Join(root, "firecracker"), filepath.Join(root, "jailer"), filepath.Join(root, "kernel"), filepath.Join(root, "image"))
	if err := os.WriteFile(configPath, []byte(configText), 0600); err != nil {
		t.Fatal(err)
	}
	_, config, err := LoadConfiguration(configPath, true)
	if err != nil {
		t.Fatal(err)
	}
	if config.HypervisorConfig.VsockFSDaemon != "/opt/kata/diod" || config.KubeletRootDir != "/custom/kubelet" {
		t.Fatalf("new configuration not loaded: daemon=%q root=%q", config.HypervisorConfig.VsockFSDaemon, config.KubeletRootDir)
	}
}
