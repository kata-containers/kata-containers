// Copyright (c) 2018 Intel Corporation
// Copyright (c) 2022 Apple Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"context"
	"errors"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"strings"
	"syscall"
	"testing"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/agent/protocols/grpc"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/moby/sys/mountinfo"
	specs "github.com/opencontainers/runtime-spec/specs-go"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

type noFSSharingHypervisor struct {
	mockHypervisor
}

func (*noFSSharingHypervisor) Capabilities(context.Context) types.Capabilities {
	return types.Capabilities{}
}

func TestSandboxSharedFilesystem(t *testing.T) {
	if os.Getuid() != 0 {
		t.Skip("Test disabled as requires root user")
	}

	assert := assert.New(t)
	// create temporary files to mount:
	testMountPath := t.TempDir()

	// create a new shared directory for our test:
	kataHostSharedDirSaved := kataHostSharedDir
	testHostDir := t.TempDir()
	kataHostSharedDir = func() string {
		return testHostDir
	}
	defer func() {
		kataHostSharedDir = kataHostSharedDirSaved
	}()

	m1Path := filepath.Join(testMountPath, "foo.txt")
	f1, err := os.Create(m1Path)
	assert.NoError(err)
	defer f1.Close()

	m2Path := filepath.Join(testMountPath, "bar.txt")
	f2, err := os.Create(m2Path)
	assert.NoError(err)
	defer f2.Close()

	// create sandbox for mounting into
	sandbox := &Sandbox{
		ctx: context.Background(),
		id:  "foobar",
		config: &SandboxConfig{
			SandboxBindMounts: []string{m1Path, m2Path},
		},
	}

	fsShare, err := NewFilesystemShare(sandbox)
	assert.Nil(err)
	sandbox.fsShare = fsShare

	// make the shared directory for our test:
	dir := kataHostSharedDir()
	err = os.MkdirAll(path.Join(dir, sandbox.id), 0777)
	assert.Nil(err)

	// Test the prepare function. We expect it to succeed
	err = sandbox.fsShare.Prepare(sandbox.ctx)
	assert.NoError(err)

	// Test the Cleanup function. We expect it to succeed for the mount to be removed.
	err = sandbox.fsShare.Cleanup(sandbox.ctx)
	assert.NoError(err)

	// After successful Cleanup, verify there are not any mounts left behind.
	stat := syscall.Stat_t{}
	mount1CheckPath := filepath.Join(getMountPath(sandbox.id), sandboxMountsDir, filepath.Base(m1Path))
	err = syscall.Stat(mount1CheckPath, &stat)
	assert.Error(err)
	assert.True(os.IsNotExist(err))

	mount2CheckPath := filepath.Join(getMountPath(sandbox.id), sandboxMountsDir, filepath.Base(m2Path))
	err = syscall.Stat(mount2CheckPath, &stat)
	assert.Error(err)
	assert.True(os.IsNotExist(err))

	// Verify that Prepare is idempotent.
	err = sandbox.fsShare.Prepare(sandbox.ctx)
	assert.NoError(err)
	err = sandbox.fsShare.Prepare(sandbox.ctx)
	assert.NoError(err)

	// Verify that Cleanup is idempotent.
	err = sandbox.fsShare.Cleanup(sandbox.ctx)
	assert.NoError(err)
	err = sandbox.fsShare.Cleanup(sandbox.ctx)
	assert.NoError(err)
}

func TestShareRootFilesystem(t *testing.T) {
	requireNewFilesystemShare := func(sandbox *Sandbox) *FilesystemShare {
		fsShare, err := NewFilesystemShare(sandbox)
		assert.NoError(t, err)
		return fsShare
	}

	testCases := map[string]struct {
		fsSharer       *FilesystemShare
		container      *Container
		wantErr        bool
		wantSharedFile *SharedFile
	}{
		"force guest pull successful": {
			fsSharer: requireNewFilesystemShare(&Sandbox{
				config: &SandboxConfig{
					ForceGuestPull: true,
				},
			}),
			container: &Container{
				id:           "container-id-abc",
				rootfsSuffix: "test-suffix",
				config: &ContainerConfig{
					Annotations: map[string]string{
						"io.kubernetes.cri.image-name": "test-image-name",
					},
					CustomSpec: &specs.Spec{
						Annotations: map[string]string{
							"io.kubernetes.cri.container-type": "",
						},
					},
				},
			},
			wantSharedFile: &SharedFile{
				containerStorages: []*grpc.Storage{{
					Fstype:     "overlay",
					Source:     "test-image-name",
					MountPoint: "/run/kata-containers/container-id-abc/test-suffix",
					Driver:     "image_guest_pull",
				}},
				guestPath: "/run/kata-containers/container-id-abc/test-suffix",
			},
		},
		"force guest pull image name missing": {
			fsSharer: requireNewFilesystemShare(&Sandbox{
				config: &SandboxConfig{
					ForceGuestPull: true,
				},
			}),
			container: &Container{
				id:           "container-id-abc",
				rootfsSuffix: "test-suffix",
				config: &ContainerConfig{
					Annotations: map[string]string{},
					CustomSpec: &specs.Spec{
						Annotations: map[string]string{
							"io.kubernetes.cri.container-type": "",
						},
					},
				},
			},
			wantErr: true,
		},
	}

	for name, tc := range testCases {
		t.Run(name, func(t *testing.T) {
			assert := assert.New(t)

			sharedFile, err := tc.fsSharer.ShareRootFilesystem(context.Background(), tc.container)
			if tc.wantErr {
				assert.Error(err)
				return
			}
			assert.NoError(err)

			assert.Equal(tc.wantSharedFile, sharedFile)
		})
	}
}

func TestShareFileName(t *testing.T) {
	testCases := map[string]struct {
		containerID    string
		source         string
		destination    string
		randHex        string
		sandboxScoped  bool
		expectedResult string
	}{
		"container scoped": {
			containerID:    "container-id-abc",
			source:         "/var/lib/kubelet/pods/poduid/volumes/kubernetes.io~empty-dir/cache",
			destination:    "/mnt/cache",
			randHex:        "0011223344556677",
			expectedResult: "container-id-abc-0011223344556677-cache",
		},
		"sandbox scoped source basename": {
			containerID:    "container-id-abc",
			source:         "/var/lib/kubelet/pods/poduid/volumes/kubernetes.io~empty-dir/cache/",
			destination:    "/mnt/different-cache-name",
			randHex:        "0011223344556677",
			sandboxScoped:  true,
			expectedResult: "sandbox-0011223344556677-cache",
		},
	}

	for name, tc := range testCases {
		t.Run(name, func(t *testing.T) {
			assert.Equal(t, tc.expectedResult, shareFileName(tc.containerID, tc.source, tc.destination, tc.randHex, tc.sandboxScoped))
		})
	}
}

func TestShareFileCopyGuestPath(t *testing.T) {
	originalKataGuestSharedDir := kataGuestSharedDir
	kataGuestSharedDir = func() string {
		return "/run/user/1002" + defaultKataGuestSharedDir
	}
	t.Cleanup(func() {
		kataGuestSharedDir = originalKataGuestSharedDir
	})

	sandbox := &Sandbox{
		ctx:        context.Background(),
		id:         "sandbox-id",
		agent:      newMockAgent(),
		hypervisor: &noFSSharingHypervisor{},
	}
	fsShare, err := NewFilesystemShare(sandbox)
	require.NoError(t, err)
	t.Cleanup(func() {
		fsShare.watcher.Close()
	})

	source := filepath.Join(t.TempDir(), "resolv.conf")
	require.NoError(t, os.WriteFile(source, []byte("nameserver 192.0.2.1\n"), 0o644))

	sharedFile, err := fsShare.ShareFile(context.Background(), &Container{id: "container-id"}, &Mount{
		Source:      source,
		Destination: "/etc/resolv.conf",
	})
	require.NoError(t, err)
	require.NotNil(t, sharedFile)

	expected := "^" + regexp.QuoteMeta(defaultKataGuestSharedDir) +
		`container-id-[0-9a-f]{16}-resolv\.conf$`
	assert.Regexp(t, expected, sharedFile.guestPath)
}

func TestCleanupSandboxShareDir(t *testing.T) {
	// Point kataHostSharedDir at a temp dir so we never touch the real one.
	// Resolve the temp root first: on systems where TMPDIR contains a
	// symlink, t.TempDir() keeps that prefix, while CleanupSandboxShareDir
	// resolves symlinks in the sandbox path parent before comparing mount
	// points. Using the resolved root keeps the fake mount paths aligned
	// with the resolved comparison root (see CodeRabbit review).
	orig := kataHostSharedDir
	testHostDir, err := filepath.EvalSymlinks(t.TempDir())
	require.NoError(t, err)
	kataHostSharedDir = func() string { return testHostDir }
	t.Cleanup(func() { kataHostSharedDir = orig })

	sandboxPath := getSandboxPath("sandbox-id")

	override := func(mountsFn func() ([]*mountinfo.Info, error), unmountFn func(string) error) {
		t.Helper()
		origGetMounts := getMounts
		origUnmount := unmountShareMountPoint
		getMounts = mountsFn
		unmountShareMountPoint = unmountFn
		t.Cleanup(func() {
			getMounts = origGetMounts
			unmountShareMountPoint = origUnmount
		})
	}

	t.Run("missing dir is a no-op", func(t *testing.T) {
		assert.NoError(t, CleanupSandboxShareDir("sandbox-missing"))
	})

	t.Run("empty dir is removed", func(t *testing.T) {
		require.NoError(t, os.MkdirAll(sandboxPath, 0o755))
		assert.NoError(t, CleanupSandboxShareDir("sandbox-id"))
		_, err := os.Lstat(sandboxPath)
		assert.True(t, os.IsNotExist(err))
	})

	t.Run("mount enumeration failure refuses removal", func(t *testing.T) {
		require.NoError(t, os.MkdirAll(sandboxPath, 0o755))
		override(func() ([]*mountinfo.Info, error) {
			return nil, errors.New("injected failure")
		}, unmountShareMountPoint)

		// Cannot enumerate mounts -> must refuse to remove anything
		// (fail-safe: deleting without proof would risk recursing into
		// host data through a surviving bind mount).
		assert.Error(t, CleanupSandboxShareDir("sandbox-id"))
		_, err := os.Lstat(sandboxPath)
		assert.NoError(t, err)
	})

	t.Run("unmount failure refuses removal", func(t *testing.T) {
		require.NoError(t, os.MkdirAll(sandboxPath, 0o755))
		override(func() ([]*mountinfo.Info, error) {
			return []*mountinfo.Info{{Mountpoint: sandboxPath}}, nil
		}, func(string) error { return errors.New("injected EBUSY") })

		// A mount that cannot be unmounted must abort cleanup and leave
		// the directory in place.
		assert.Error(t, CleanupSandboxShareDir("sandbox-id"))
		_, err := os.Lstat(sandboxPath)
		assert.NoError(t, err)
	})

	t.Run("surviving mount after unmount refuses removal", func(t *testing.T) {
		require.NoError(t, os.MkdirAll(sandboxPath, 0o755))
		override(func() ([]*mountinfo.Info, error) {
			// The mount stays present on the post-unmount sweep even
			// though the umount call reported success (e.g. lazy
			// unmount not yet released).
			return []*mountinfo.Info{{Mountpoint: sandboxPath}}, nil
		}, func(string) error {
			return nil
		})

		// Refuse to remove anything while a mount remains, even after an
		// apparently successful unmount, to avoid recursively deleting
		// host data through a surviving bind mount.
		assert.Error(t, CleanupSandboxShareDir("sandbox-id"))
		_, err := os.Lstat(sandboxPath)
		assert.NoError(t, err)
	})

	t.Run("mounts unmounted then dir removed", func(t *testing.T) {
		require.NoError(t, os.MkdirAll(sandboxPath, 0o755))
		unmounted := false
		override(func() ([]*mountinfo.Info, error) {
			if !unmounted {
				return []*mountinfo.Info{{Mountpoint: sandboxPath}}, nil
			}
			return nil, nil
		}, func(string) error {
			unmounted = true
			return nil
		})

		// Sanity: after all mounts are released the directory is removed.
		assert.NoError(t, CleanupSandboxShareDir("sandbox-id"))
		_, err := os.Lstat(sandboxPath)
		assert.True(t, os.IsNotExist(err))
	})

	t.Run("symlinked host dir matches resolved mount points", func(t *testing.T) {
		// Simulate a rootless deployment where the sandbox share dir is
		// reached through a symlink: /proc/self/mountinfo reports the
		// *resolved* mount point, so cleanup must match against it and not
		// miss a surviving bind mount.
		realDir := filepath.Join(testHostDir, "real")
		require.NoError(t, os.MkdirAll(realDir, 0o755))
		linkDir := filepath.Join(testHostDir, "link")
		require.NoError(t, os.Symlink(realDir, linkDir))
		sandboxRealPath := filepath.Join(realDir, "sandbox-id")
		require.NoError(t, os.MkdirAll(sandboxRealPath, 0o755))
		// Point the sandbox path under the symlinked dir.
		origKataHost := kataHostSharedDir
		kataHostSharedDir = func() string { return linkDir + "/" }
		t.Cleanup(func() { kataHostSharedDir = origKataHost })

		// A surviving bind mount on the *resolved* path must be detected and
		// refuse removal, even though the caller-visible path is a symlink.
		override(func() ([]*mountinfo.Info, error) {
			return []*mountinfo.Info{{Mountpoint: sandboxRealPath}}, nil
		}, unmountShareMountPoint)

		assert.Error(t, CleanupSandboxShareDir("sandbox-id"))
		if _, err := os.Lstat(linkDir); err != nil {
			t.Fatalf("symlink was removed: %v", err)
		}
		if _, err := os.Lstat(sandboxRealPath); err != nil {
			t.Fatalf("resolved sandbox dir was removed: %v", err)
		}
	})

	t.Run("sandbox id being a symlink refuses cleanup", func(t *testing.T) {
		// When <sandbox-id> itself is a symlink (e.g. a corrupted rootless
		// entry), cleanup must refuse entirely: neither the mount scan nor
		// removal may follow it, since the target may be unrelated host
		// data (the target could even contain its own mounts, which we must
		// not detach).
		sandboxLink := getSandboxPath("sandbox-symlink")
		require.NoError(t, os.MkdirAll(testHostDir, 0o755))
		targetDir := filepath.Join(testHostDir, "unrelated-target")
		require.NoError(t, os.MkdirAll(targetDir, 0o755))
		require.NoError(t, os.Symlink(targetDir, sandboxLink))

		called := false
		override(func() ([]*mountinfo.Info, error) {
			called = true
			return nil, nil
		}, unmountShareMountPoint)

		assert.Error(t, CleanupSandboxShareDir("sandbox-symlink"))
		assert.False(t, called, "mount scan must not run for a symlinked sandbox id")
		// Neither the link nor its target may be touched.
		if _, err := os.Lstat(sandboxLink); err != nil {
			t.Fatalf("symlink entry was removed: %v", err)
		}
		if _, err := os.Lstat(targetDir); err != nil {
			t.Fatalf("symlink target was removed: %v", err)
		}
	})

	t.Run("EINVAL on vanished slave mount is tolerated", func(t *testing.T) {
		// With mount propagation, unmounting a master entry also detaches
		// its slave copies; a later snapshot entry may already be gone and
		// unmount(2) then returns EINVAL. Mirror upstream umount_all and
		// tolerate it -- the fresh re-enumeration still guards removal.
		require.NoError(t, os.MkdirAll(sandboxPath, 0o755))
		sawMaster := false
		override(func() ([]*mountinfo.Info, error) {
			if !sawMaster {
				// First enumeration: both the master (mounts/a) and its
				// slave copy (shared/a) are listed.
				return []*mountinfo.Info{
					{Mountpoint: filepath.Join(sandboxPath, "mounts", "a")},
					{Mountpoint: filepath.Join(sandboxPath, "shared", "a")},
				}, nil
			}
			// Re-enumeration after unmount: the master was detached, so
			// nothing remains under the sandbox dir.
			return nil, nil
		}, func(path string) error {
			// Tolerate EINVAL on the already-vanished entry; the master
			// unmount actually succeeds.
			if strings.HasSuffix(path, "shared/a") {
				return syscall.EINVAL
			}
			sawMaster = true
			return nil
		})

		assert.NoError(t, CleanupSandboxShareDir("sandbox-id"))
		// The directory must have been removed: the vanished slave was
		// tolerated and no mount remains to guard removal.
		if _, err := os.Lstat(sandboxPath); !os.IsNotExist(err) {
			t.Fatalf("dir not removed after EINVAL tolerance: %v", err)
		}
	})
}
