// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
)

// Root normalization must not prevent excluded system volumes from registering
// their CopyFile mappings and dispatching atomic-writer rotation events.
func TestVsockFSKubeletSymlinkVolumeRotation(t *testing.T) {
	for _, sourceRoot := range []string{"canonical", "configured", "intermediate"} {
		for _, volumeType := range []string{"secret", "configmap", "projected", "downward-api"} {
			t.Run(sourceRoot+"/"+volumeType, func(t *testing.T) {
				root := t.TempDir()
				canonical := filepath.Join(root, "kubelet")
				require.NoError(t, os.Mkdir(canonical, 0700))
				alias := filepath.Join(root, "alias")
				chain := filepath.Join(root, "chain")
				require.NoError(t, os.Symlink(canonical, alias))
				require.NoError(t, os.Symlink("alias", chain))
				base := map[string]string{"canonical": canonical, "configured": chain, "intermediate": alias}[sourceRoot]
				volume := filepath.Join(base, "pods/00000000-0000-0000-0000-000000000000/volumes/kubernetes.io~"+volumeType, "test")
				oldName := "..2026_10_29_10_00_00.123456"
				oldDir := filepath.Join(volume, oldName)
				require.NoError(t, os.MkdirAll(oldDir, 0700))
				require.NoError(t, os.WriteFile(filepath.Join(oldDir, "key"), []byte("old"), 0600))
				require.NoError(t, os.Symlink(oldName, filepath.Join(volume, "..data")))
				require.NoError(t, os.Symlink("..data/key", filepath.Join(volume, "key")))
				f, err := NewFilesystemShare(&Sandbox{
					config: &SandboxConfig{KubeletRootDir: chain, HypervisorConfig: HypervisorConfig{VsockFSDaemon: "/bin/cat"}},
					agent:  newMockAgent(), hypervisor: &firecracker{},
				})
				require.NoError(t, err)
				t.Cleanup(func() { f.watcher.Close() })
				shared, err := f.ShareFile(context.Background(), &Container{id: "test"}, &Mount{Type: "bind", Source: volume, Destination: "/config", ReadOnly: true})
				require.NoError(t, err)
				require.NotNil(t, shared)
				require.Empty(t, shared.volumeStorages, "system volume must not become a vsock export")
				require.NotEmpty(t, f.srcDstMap[filepath.Join(volume, "..data")], "excluded volume lost its update mapping")
				require.Contains(t, f.watcher.WatchList(), oldDir, "excluded volume lost its timestamp watch")

				done := make(chan error, 1)
				go func() { done <- f.StartFileEventWatcher(context.Background()) }()
				t.Cleanup(func() {
					f.StopFileEventWatcher(context.Background())
					select {
					case err := <-done:
						require.NoError(t, err)
					case <-time.After(5 * time.Second):
						t.Error("file event loop did not stop")
					}
				})
				newName := "..2026_10_29_10_01_00.654321"
				newDir := filepath.Join(volume, newName)
				require.NoError(t, os.Mkdir(newDir, 0700))
				require.NoError(t, os.WriteFile(filepath.Join(newDir, "key"), []byte("new"), 0600))
				require.NoError(t, os.Symlink(newName, filepath.Join(volume, "..data_tmp")))
				require.NoError(t, os.Rename(filepath.Join(volume, "..data_tmp"), filepath.Join(volume, "..data")))
				require.NoError(t, os.RemoveAll(oldDir))
				require.Eventually(t, func() bool {
					f.srcDstMapLock.Lock()
					defer f.srcDstMapLock.Unlock()
					return len(f.srcDstMap[filepath.Join(newDir, "key")]) != 0
				}, 5*time.Second, 10*time.Millisecond, "rotation event did not dispatch the updated volume")
				require.Contains(t, f.watcher.WatchList(), newDir, "rotation lost the next timestamp watch")
			})
		}
	}
}
