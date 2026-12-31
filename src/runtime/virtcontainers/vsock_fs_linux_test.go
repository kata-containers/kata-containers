// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"context"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/agent/protocols/grpc"
)

func TestVsockFSParentExitStopsDaemon(t *testing.T) {
	if root := os.Getenv("KATA_VSOCK_FS_PARENT_TEST"); root != "" {
		_, err := newVsockFSExport(filepath.Join(root, "socket"), filepath.Join(root, "daemon"), root, "/dev/null")
		if err != nil {
			t.Fatal(err)
		}
		for {
			time.Sleep(time.Hour)
		}
	}
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "daemon"), []byte("#!/bin/sh\nprintf ready >&3\nexec /bin/cat <&3 >&3\n"), 0700); err != nil {
		t.Fatal(err)
	}
	parent := exec.Command(os.Args[0], "-test.run=^TestVsockFSParentExitStopsDaemon$")
	parent.Env = append(os.Environ(), "KATA_VSOCK_FS_PARENT_TEST="+root)
	if err := parent.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() { _ = parent.Process.Kill(); _ = parent.Wait() }()
	var connection net.Conn
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		var err error
		connection, err = net.Dial("unix", filepath.Join(root, "socket"))
		if err == nil {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if connection == nil {
		t.Fatal("parent listener did not become ready")
	}
	defer connection.Close()
	connection.SetDeadline(time.Now().Add(3 * time.Second))
	buffer := make([]byte, 5)
	if _, err := io.ReadFull(connection, buffer); err != nil || string(buffer) != "ready" {
		t.Fatalf("daemon not ready: %q %v", buffer, err)
	}
	if err := parent.Process.Kill(); err != nil {
		t.Fatal(err)
	}
	if err := parent.Wait(); err == nil {
		t.Fatal("expected killed parent")
	}
	_, err := connection.Read(make([]byte, 1))
	if err == nil {
		t.Fatal("daemon remained connected after parent exit")
	}
	if timeout, ok := err.(net.Error); ok && timeout.Timeout() {
		t.Fatal("daemon survived parent exit")
	}
}

func TestVsockFSConnectAndCleanup(t *testing.T) {
	root := t.TempDir()
	daemon := filepath.Join(root, "diod-test")
	if err := os.WriteFile(daemon, []byte("#!/bin/sh\nprintf 9p-connected >&3\nexec /bin/cat <&3 >&3\n"), 0700); err != nil {
		t.Fatal(err)
	}
	export, err := newVsockFSExport(filepath.Join(root, "socket"), daemon, root, "/dev/null")
	if err != nil {
		t.Fatal(err)
	}
	defer export.stop()
	connection, err := net.Dial("unix", filepath.Join(root, "socket"))
	if err != nil {
		t.Fatal(err)
	}
	defer connection.Close()
	connection.SetDeadline(time.Now().Add(3 * time.Second))
	buffer := make([]byte, 12)
	if _, err := io.ReadFull(connection, buffer); err != nil {
		t.Fatal(err)
	}
	if string(buffer) != "9p-connected" {
		t.Fatalf("connection data %q", buffer)
	}
	if err := export.stop(); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Lstat(filepath.Join(root, "socket")); !os.IsNotExist(err) {
		t.Fatalf("socket not cleaned: %v", err)
	}
	if _, err := connection.Read(buffer); err == nil {
		t.Fatal("connection remained open after cleanup")
	}
}

func TestVsockFSDaemonFailureIsReported(t *testing.T) {
	root := t.TempDir()
	daemon := filepath.Join(root, "not-a-binary")
	if err := os.WriteFile(daemon, []byte("invalid executable"), 0700); err != nil {
		t.Fatal(err)
	}
	export, err := newVsockFSExport(filepath.Join(root, "socket"), daemon, root, "/dev/null")
	if err != nil {
		t.Fatal(err)
	}
	defer export.stop()
	connection, err := net.Dial("unix", filepath.Join(root, "socket"))
	if err != nil {
		t.Fatal(err)
	}
	defer connection.Close()
	connection.SetDeadline(time.Now().Add(time.Second))
	_, _ = connection.Read(make([]byte, 1))
	if err := export.stop(); err == nil || !strings.Contains(err.Error(), "exec") {
		t.Fatalf("missing export failure: %v", err)
	}
}

func TestVsockFSUnexpectedExitIsReported(t *testing.T) {
	root := t.TempDir()
	daemon := filepath.Join(root, "daemon")
	if err := os.WriteFile(daemon, []byte("#!/bin/sh\nprintf ready >&3\nexit 23\n"), 0700); err != nil {
		t.Fatal(err)
	}
	export, err := newVsockFSExport(filepath.Join(root, "socket"), daemon, root, "/dev/null")
	if err != nil {
		t.Fatal(err)
	}
	defer export.stop()
	connection, err := net.Dial("unix", filepath.Join(root, "socket"))
	if err != nil {
		t.Fatal(err)
	}
	defer connection.Close()
	connection.SetDeadline(time.Now().Add(3 * time.Second))
	buffer, err := io.ReadAll(connection)
	if err != nil || string(buffer) != "ready" {
		t.Fatalf("daemon response %q: %v", buffer, err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for {
		export.mu.Lock()
		finished := len(export.children) == 0
		export.mu.Unlock()
		if finished {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("daemon exit not observed")
		}
		time.Sleep(time.Millisecond)
	}
	if err := export.stop(); err == nil || !strings.Contains(err.Error(), "exit status 23") {
		t.Fatalf("unexpected export exit was lost: %v", err)
	}
}

func failedVsockFSExport(t *testing.T) *vsockFSExport {
	t.Helper()
	root := t.TempDir()
	daemon := filepath.Join(root, "invalid-daemon")
	if err := os.WriteFile(daemon, []byte("invalid executable"), 0700); err != nil {
		t.Fatal(err)
	}
	export, err := newVsockFSExport(filepath.Join(root, "socket"), daemon, root, "/dev/null")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = export.stop() })
	connection, err := net.Dial("unix", filepath.Join(root, "socket"))
	if err != nil {
		t.Fatal(err)
	}
	defer connection.Close()
	connection.SetDeadline(time.Now().Add(3 * time.Second))
	_, _ = connection.Read(make([]byte, 1))
	return export
}

func TestVsockFSContainerCleanupReturnsExportFailure(t *testing.T) {
	f, err := NewFilesystemShare(&Sandbox{id: "vsock-cleanup-test"})
	if err != nil {
		t.Fatal(err)
	}
	defer f.watcher.Close()
	f.vsockFSExports = map[string]map[string]*vsockFSExport{
		"test": {"/shared": failedVsockFSExport(t)},
	}
	c := &Container{id: "test", sandbox: &Sandbox{fsShare: f}}
	if err := c.unmountHostMounts(context.Background()); err == nil || !strings.Contains(err.Error(), "exec") {
		t.Fatalf("container cleanup hid export failure: %v", err)
	}
}

func TestVsockFSCleanupContinuesAfterExportFailure(t *testing.T) {
	original := kataHostSharedDir
	root := t.TempDir()
	kataHostSharedDir = func() string { return root }
	t.Cleanup(func() { kataHostSharedDir = original })
	f, err := NewFilesystemShare(&Sandbox{id: "vsock-cleanup-test", config: &SandboxConfig{}})
	if err != nil {
		t.Fatal(err)
	}
	defer f.watcher.Close()
	if err := f.Prepare(context.Background()); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = f.Cleanup(context.Background()) })
	f.vsockFSExports = map[string]map[string]*vsockFSExport{
		"test": {"/shared": failedVsockFSExport(t)},
	}
	if err := f.Cleanup(context.Background()); err == nil || !strings.Contains(err.Error(), "exec") {
		t.Fatalf("filesystem cleanup hid export failure: %v", err)
	}
	if _, err := os.Lstat(getSandboxPath(f.sandbox.id)); !os.IsNotExist(err) {
		t.Fatalf("filesystem cleanup abandoned sandbox paths: %v", err)
	}
}

func TestVsockFSRecoveredCleanupRemovesEmptyDirectories(t *testing.T) {
	original := kataHostSharedDir
	root := t.TempDir()
	kataHostSharedDir = func() string { return root }
	t.Cleanup(func() { kataHostSharedDir = original })
	s := &Sandbox{id: "recovered-vsockfs", config: &SandboxConfig{
		HypervisorType:   FirecrackerHypervisor,
		HypervisorConfig: HypervisorConfig{VsockFSDaemon: "/candidate/diod"},
	}}
	for _, name := range []string{"shared", "mounts"} {
		if err := os.MkdirAll(filepath.Join(root, s.id, name), 0700); err != nil {
			t.Fatal(err)
		}
	}
	f, err := NewFilesystemShare(s)
	if err != nil {
		t.Fatal(err)
	}
	defer f.watcher.Close()
	if err := f.Cleanup(context.Background()); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Lstat(filepath.Join(root, s.id)); !os.IsNotExist(err) {
		t.Fatalf("reconstructed cleanup left empty runtime directory: %v", err)
	}
	if err := f.Cleanup(context.Background()); err != nil {
		t.Fatalf("repeated recovered cleanup failed: %v", err)
	}
}

func TestVsockFSRecoveredCleanupPreservesData(t *testing.T) {
	original := kataHostSharedDir
	root := t.TempDir()
	kataHostSharedDir = func() string { return root }
	t.Cleanup(func() { kataHostSharedDir = original })
	s := &Sandbox{id: "recovered-vsockfs", config: &SandboxConfig{
		HypervisorType:   FirecrackerHypervisor,
		HypervisorConfig: HypervisorConfig{VsockFSDaemon: "/candidate/diod"},
	}}
	file := filepath.Join(root, s.id, "shared", "keep")
	if err := os.MkdirAll(filepath.Dir(file), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(file, []byte("keep-data"), 0600); err != nil {
		t.Fatal(err)
	}
	f, err := NewFilesystemShare(s)
	if err != nil {
		t.Fatal(err)
	}
	defer f.watcher.Close()
	if err := f.Cleanup(context.Background()); err == nil {
		t.Fatal("recovered cleanup accepted a nonempty directory")
	}
	if content, err := os.ReadFile(file); err != nil || string(content) != "keep-data" {
		t.Fatalf("recovered cleanup altered data: %q %v", content, err)
	}
}

func TestVsockFSRecoveredCleanupRejectsMountedDirectory(t *testing.T) {
	original := kataHostSharedDir
	root := t.TempDir()
	kataHostSharedDir = func() string { return root }
	t.Cleanup(func() { kataHostSharedDir = original })
	s := &Sandbox{id: "recovered-vsockfs", config: &SandboxConfig{
		HypervisorType:   FirecrackerHypervisor,
		HypervisorConfig: HypervisorConfig{VsockFSDaemon: "/candidate/diod"},
	}}
	destination := filepath.Join(root, s.id, "shared")
	if err := os.MkdirAll(destination, 0700); err != nil {
		t.Fatal(err)
	}
	source := t.TempDir()
	if err := syscall.Mount(source, destination, "", syscall.MS_BIND, ""); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = syscall.Unmount(destination, syscall.MNT_DETACH) })
	f, err := NewFilesystemShare(s)
	if err != nil {
		t.Fatal(err)
	}
	defer f.watcher.Close()
	if err := f.Cleanup(context.Background()); err == nil {
		t.Fatal("recovered cleanup accepted a mounted directory")
	}
	if err := syscall.Unmount(destination, syscall.MNT_DETACH); err != nil {
		t.Fatalf("recovered cleanup changed the live mount: %v", err)
	}
}

func TestVsockFSRecoveredCleanupDisabledIsUnchanged(t *testing.T) {
	original := kataHostSharedDir
	root := t.TempDir()
	kataHostSharedDir = func() string { return root }
	t.Cleanup(func() { kataHostSharedDir = original })
	for _, hypervisor := range []HypervisorType{FirecrackerHypervisor, QemuHypervisor} {
		s := &Sandbox{id: string(hypervisor), config: &SandboxConfig{HypervisorType: hypervisor}}
		if hypervisor == QemuHypervisor {
			s.config.HypervisorConfig.VsockFSDaemon = "/candidate/diod"
		}
		path := filepath.Join(root, s.id, "shared")
		if err := os.MkdirAll(path, 0700); err != nil {
			t.Fatal(err)
		}
		f, err := NewFilesystemShare(s)
		if err != nil {
			t.Fatal(err)
		}
		defer f.watcher.Close()
		if err := f.Cleanup(context.Background()); err != nil {
			t.Fatal(err)
		}
		if _, err := os.Stat(path); err != nil {
			t.Fatalf("disabled or non-FC cleanup changed behavior: %v", err)
		}
	}
}

func TestVsockFSMissingDirectoryFails(t *testing.T) {
	root := t.TempDir()
	got, err := vsockFSDirectory(filepath.Join(root, "missing"), filepath.Join(root, "kubelet"))
	if err == nil || got != "" {
		t.Fatalf("missing source accepted: %q %v", got, err)
	}
}

func TestVsockFSDirectorySelection(t *testing.T) {
	root := t.TempDir()
	allowed := filepath.Join(root, "exports")
	child := filepath.Join(allowed, "project")
	sibling := filepath.Join(root, "exports-other")
	for _, path := range []string{child, sibling} {
		if err := os.MkdirAll(path, 0700); err != nil {
			t.Fatal(err)
		}
	}
	file := filepath.Join(child, "file")
	if err := os.WriteFile(file, []byte("unchanged"), 0600); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(allowed, "outside")
	if err := os.Symlink(sibling, link); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name, source string
		want         bool
	}{
		{"root", allowed, false}, {"child", child, false},
		{"sibling", sibling, true}, {"file", file, false}, {"symlink outside", link, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := vsockFSDirectory(tc.source, allowed)
			if err != nil {
				t.Fatal(err)
			}
			if (got != "") != tc.want {
				t.Fatalf("selected %q, want selection=%v", got, tc.want)
			}
		})
	}
}

func TestVsockFSStoragePreservesReadOnly(t *testing.T) {
	storage := vsockFSStorage("/data/export", "/run/kata-containers/shared/containers/test", 10001, true)
	if storage.Driver != "9p-vsock" || storage.Source != "/data/export" || storage.Fstype != "9p" || storage.MountPoint != "/run/kata-containers/shared/containers/test" {
		t.Fatalf("unexpected storage: %+v", storage)
	}
	if !reflect.DeepEqual(storage.DriverOptions, []string{"port=10001"}) || !reflect.DeepEqual(storage.Options, []string{"ro"}) {
		t.Fatalf("unexpected options: %+v", storage)
	}
	if got := vsockFSStorage("/data/export", "/guest/rw", 10002, false).Options; !reflect.DeepEqual(got, []string{"rw"}) {
		t.Fatalf("rw options: %v", got)
	}
}

func TestVsockFSCheckpointFailsClosed(t *testing.T) {
	root := t.TempDir()
	for _, name := range []string{"memory", "state"} {
		if err := os.WriteFile(filepath.Join(root, name), []byte(name), 0600); err != nil {
			t.Fatal(err)
		}
	}
	for _, operation := range []string{"pause", "save", "restore"} {
		t.Run(operation, func(t *testing.T) {
			s := &Sandbox{hypervisor: &mockHypervisor{}, config: &SandboxConfig{
				HypervisorType: FirecrackerHypervisor,
				HypervisorConfig: HypervisorConfig{
					VsockFSDaemon: "/candidate/diod",
					MemoryPath:    filepath.Join(root, "memory"), DevicesStatePath: filepath.Join(root, "state"),
				},
				RestoreConfig: &VMRestoreConfig{SourcePath: root},
			}}
			var err error
			switch operation {
			case "pause":
				err = s.PauseVM(context.Background())
			case "save":
				err = s.SaveVM()
			case "restore":
				err = s.restoreVM(context.Background(), nil)
			}
			if err == nil || !strings.Contains(err.Error(), "snapshot is not supported with vsock filesystem sharing") {
				t.Fatalf("%s did not reject unsupported sharing snapshot: %v", operation, err)
			}
		})
	}
}

func TestVsockFSDisabledCheckpointIsUnchanged(t *testing.T) {
	for _, tc := range []struct {
		name       string
		hypervisor HypervisorType
		daemon     string
	}{
		{"disabled", FirecrackerHypervisor, ""},
		{"non Firecracker", MockHypervisor, "/candidate/diod"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			s := &Sandbox{hypervisor: &mockHypervisor{}, config: &SandboxConfig{
				HypervisorType: tc.hypervisor,
				HypervisorConfig: HypervisorConfig{
					VsockFSDaemon: tc.daemon,
					MemoryPath:    filepath.Join(root, "memory"), DevicesStatePath: filepath.Join(root, "state"),
				},
			}}
			if err := s.PauseVM(context.Background()); err != nil {
				t.Fatalf("disabled sharing changed pause: %v", err)
			}
			if err := s.SaveVM(); err != nil {
				t.Fatalf("disabled sharing changed save: %v", err)
			}
			if err := s.restoreVM(context.Background(), nil); err == nil || !strings.Contains(err.Error(), "missing restore configuration") {
				t.Fatalf("disabled sharing changed restore validation: %v", err)
			}
		})
	}
}

func TestVsockFSMultipleVolumesAndContainerIsolation(t *testing.T) {
	root := t.TempDir()
	daemon := filepath.Join(root, "daemon")
	if err := os.WriteFile(daemon, []byte("#!/bin/sh\nexec /bin/cat <&3 >&3\n"), 0700); err != nil {
		t.Fatal(err)
	}
	fc := &firecracker{vmPath: root, hybridSocketPath: filepath.Join(root, "v")}
	s := &Sandbox{config: &SandboxConfig{HypervisorType: FirecrackerHypervisor, HypervisorConfig: HypervisorConfig{
		VsockFSDaemon: daemon,
	}}, hypervisor: fc}
	f, err := NewFilesystemShare(s)
	if err != nil {
		t.Fatal(err)
	}
	s.fsShare = f
	t.Cleanup(func() { _ = f.cleanupVsockFS(context.Background()); _ = f.watcher.Close() })
	containers := []*Container{{id: "first", sandbox: s}, {id: "second", sandbox: s}}
	type outcome struct {
		storages []*grpc.Storage
		mounts   map[string]Mount
		err      error
	}
	results := make(chan outcome, len(containers))
	for _, c := range containers {
		c.mounts = []Mount{
			{Type: "bind", Source: root, Destination: "/rw", Options: []string{"rbind", "rw"}},
			{Type: "bind", Source: root, Destination: "/ro", Options: []string{"rbind", "ro"}, ReadOnly: true},
		}
		go func(c *Container) {
			mounts := make(map[string]Mount)
			storages, err := c.mountSharedDirMounts(context.Background(), mounts, make(map[string]Mount))
			results <- outcome{storages, mounts, err}
		}(c)
	}
	ports, guestPaths := make(map[string]bool), make(map[string]bool)
	for range containers {
		result := <-results
		if result.err != nil || len(result.storages) != 2 || len(result.mounts) != 2 {
			t.Fatalf("volume forwarding: %+v", result)
		}
		for index, storage := range result.storages {
			mode, destination := "rw", "/rw"
			if index == 1 {
				mode, destination = "ro", "/ro"
			}
			if storage.Driver != "9p-vsock" || !reflect.DeepEqual(storage.Options, []string{mode}) {
				t.Fatalf("storage lost driver or access mode: %+v", storage)
			}
			if len(storage.DriverOptions) != 1 || ports[storage.DriverOptions[0]] || guestPaths[storage.MountPoint] {
				t.Fatalf("volumes reused port or guest path: %+v", storage)
			}
			ports[storage.DriverOptions[0]], guestPaths[storage.MountPoint] = true, true
			if result.mounts[destination].Source != storage.MountPoint {
				t.Fatalf("OCI source does not match volume mount: %+v", result.mounts[destination])
			}
		}
	}
	connections := make([]net.Conn, len(containers))
	for index, c := range containers {
		connection, err := net.Dial("unix", f.vsockFSExports[c.id]["/rw"].path)
		if err != nil {
			t.Fatal(err)
		}
		connections[index] = connection
		t.Cleanup(func() { _ = connection.Close() })
		connection.SetDeadline(time.Now().Add(3 * time.Second))
		if _, err := connection.Write([]byte("ready")); err != nil {
			t.Fatal(err)
		}
		buffer := make([]byte, 5)
		if _, err := io.ReadFull(connection, buffer); err != nil || string(buffer) != "ready" {
			t.Fatalf("export did not respond: %q %v", buffer, err)
		}
	}
	if err := containers[0].unmountHostMounts(context.Background()); err != nil {
		t.Fatal(err)
	}
	if _, err := connections[0].Read(make([]byte, 1)); err == nil {
		t.Fatal("first container export remained open")
	} else if timeout, ok := err.(net.Error); ok && timeout.Timeout() {
		t.Fatal("first container export did not close")
	}
	if _, err := connections[1].Write([]byte("alive")); err != nil {
		t.Fatal(err)
	}
	buffer := make([]byte, 5)
	if _, err := io.ReadFull(connections[1], buffer); err != nil || string(buffer) != "alive" {
		t.Fatalf("cleaning first container stopped second export: %q %v", buffer, err)
	}
	if err := containers[1].unmountHostMounts(context.Background()); err != nil {
		t.Fatal(err)
	}
	matches, err := filepath.Glob(fc.hybridSocketPath + "_*")
	if err != nil || len(matches) != 0 {
		t.Fatalf("volume sockets remain: %v %v", matches, err)
	}
}

func TestVsockFSPartialVolumeFailureCanBeCleaned(t *testing.T) {
	root := t.TempDir()
	bad := filepath.Join(root, "bad,export")
	if err := os.Mkdir(bad, 0700); err != nil {
		t.Fatal(err)
	}
	fc := &firecracker{vmPath: root, hybridSocketPath: filepath.Join(root, "v")}
	s := &Sandbox{config: &SandboxConfig{HypervisorConfig: HypervisorConfig{
		VsockFSDaemon: "/bin/cat",
	}}, hypervisor: fc}
	f, err := NewFilesystemShare(s)
	if err != nil {
		t.Fatal(err)
	}
	s.fsShare = f
	t.Cleanup(func() { _ = f.cleanupVsockFS(context.Background()); _ = f.watcher.Close() })
	c := &Container{id: "failed", sandbox: s, mounts: []Mount{
		{Type: "bind", Source: root, Destination: "/first"},
		{Type: "bind", Source: bad, Destination: "/second"},
	}}
	storages, err := c.mountSharedDirMounts(context.Background(), make(map[string]Mount), make(map[string]Mount))
	if err == nil || !strings.Contains(err.Error(), "invalid vsock fs export path") || len(storages) != 1 {
		t.Fatalf("partial error silently copied or lost: %+v %v", storages, err)
	}
	if err := c.unmountHostMounts(context.Background()); err != nil {
		t.Fatal(err)
	}
	matches, err := filepath.Glob(fc.hybridSocketPath + "_*")
	if err != nil || len(matches) != 0 {
		t.Fatalf("partial failure left export sockets: %v %v", matches, err)
	}
}

func TestVsockFSFailureDoesNotCopy(t *testing.T) {
	root := t.TempDir()
	for _, tc := range []struct {
		name, daemon, socket, wantError string
	}{
		{"missing socket", "/bin/cat", "", "Firecracker socket unavailable"},
		{"invalid daemon", "/does-not-exist/diod", filepath.Join(root, "v"), "vsock fs daemon:"},
		{"long socket", "/bin/cat", filepath.Join(root, strings.Repeat("v", 108)), "socket path too long"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := NewFilesystemShare(&Sandbox{config: &SandboxConfig{HypervisorConfig: HypervisorConfig{
				VsockFSDaemon: tc.daemon,
			}}, hypervisor: &firecracker{vmPath: root, hybridSocketPath: tc.socket}})
			if err != nil {
				t.Fatal(err)
			}
			defer f.watcher.Close()
			defer f.cleanupVsockFS(context.Background())
			_, err = f.ShareFile(context.Background(), &Container{id: "test"}, &Mount{Type: "bind", Source: root, Destination: "/output"})
			if err == nil || !strings.Contains(err.Error(), tc.wantError) {
				t.Fatalf("expected %q without CopyFile fallback, got %v", tc.wantError, err)
			}
		})
	}
}
