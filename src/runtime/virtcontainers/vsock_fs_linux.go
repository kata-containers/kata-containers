// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"context"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
	"unicode/utf8"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/agent/protocols/grpc"
)

// Each export owns its listener and only runs diod while a guest is connected.
// Inherited stream descriptors avoid a second socket or a TCP relay.
type vsockFSExport struct {
	listener   *net.UnixListener
	path       string
	daemon     string
	source     string
	config     string
	mu         sync.Mutex
	closed     bool
	failure    error
	children   map[*exec.Cmd]chan struct{}
	acceptDone chan struct{}
}

func vsockFSDirectory(source, kubeletRoot string) (string, error) {
	if !filepath.IsAbs(source) {
		return "", nil
	}
	resolved, err := filepath.EvalSymlinks(source)
	if err != nil {
		return "", err
	}
	info, err := os.Stat(resolved)
	if err != nil {
		return "", err
	}
	if !info.IsDir() {
		return "", nil
	}
	if kubeletRoot == "" {
		kubeletRoot = defaultKubernetesRootDir
	}
	if !filepath.IsAbs(kubeletRoot) {
		return "", fmt.Errorf("kubelet root must be absolute: %q", kubeletRoot)
	}
	kubeletRoot = filepath.Clean(kubeletRoot)
	resolvedRoot, err := filepath.EvalSymlinks(kubeletRoot)
	if os.IsNotExist(err) {
		resolvedRoot = kubeletRoot
	} else if err != nil {
		return "", err
	}
	// Also check the lexical source against the resolved root: a link inside
	// an aliased kubelet tree must not export a directory outside that tree.
	for _, root := range []string{kubeletRoot, resolvedRoot} {
		for _, path := range []string{source, resolved} {
			rel, err := filepath.Rel(root, path)
			if err != nil {
				return "", err
			}
			if rel != ".." && !strings.HasPrefix(rel, ".."+string(os.PathSeparator)) {
				return "", nil
			}
		}
	}
	if !utf8.ValidString(resolved) || strings.ContainsAny(resolved, ",\x00\n\r") {
		return "", fmt.Errorf("invalid vsock fs export path %q", resolved)
	}
	return resolved, nil
}

func vsockFSStorage(source, guestPath string, port uint32, readOnly bool) *grpc.Storage {
	mode := "rw"
	if readOnly {
		mode = "ro"
	}
	return &grpc.Storage{Driver: "9p-vsock", Source: source, Fstype: "9p", MountPoint: guestPath,
		DriverOptions: []string{"port=" + strconv.FormatUint(uint64(port), 10)}, Options: []string{mode}}
}

func newVsockFSExport(path, daemon, source, config string) (*vsockFSExport, error) {
	if !filepath.IsAbs(daemon) {
		return nil, fmt.Errorf("vsock fs daemon must be absolute")
	}
	info, err := os.Stat(daemon)
	if err != nil {
		return nil, fmt.Errorf("vsock fs daemon: %w", err)
	}
	if !info.Mode().IsRegular() || info.Mode().Perm()&0111 == 0 {
		return nil, fmt.Errorf("vsock fs daemon is not executable")
	}
	if len(path) >= 108 {
		return nil, fmt.Errorf("vsock fs socket path too long")
	}
	listener, err := net.ListenUnix("unix", &net.UnixAddr{Name: path, Net: "unix"})
	if err != nil {
		return nil, err
	}
	if err = os.Chmod(path, 0600); err != nil {
		listener.Close()
		return nil, err
	}
	export := &vsockFSExport{listener: listener, path: path, daemon: daemon, source: source, config: config,
		children: make(map[*exec.Cmd]chan struct{}), acceptDone: make(chan struct{})}
	go export.accept()
	return export, nil
}

func (e *vsockFSExport) accept() {
	// Linux ties Pdeathsig to the creating thread, not just the process.
	// Retain that thread for the export's lifetime so Go cannot retire it.
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	defer close(e.acceptDone)
	for {
		connection, err := e.listener.AcceptUnix()
		if err != nil {
			return
		}
		file, err := connection.File()
		connection.Close()
		if err != nil {
			continue
		}
		cmd := exec.Command(e.daemon, "--foreground", "--config-file", e.config,
			"--no-auth", "--runas-uid", "0", "--export", e.source, "--rfdno", "3", "--wfdno", "3")
		cmd.ExtraFiles = []*os.File{file}
		cmd.Stderr = os.Stderr
		cmd.SysProcAttr = &syscall.SysProcAttr{Pdeathsig: syscall.SIGKILL}
		e.mu.Lock()
		if e.closed {
			e.mu.Unlock()
			file.Close()
			return
		}
		err = cmd.Start()
		file.Close()
		if err != nil {
			e.failure = fmt.Errorf("start vsock fs export: %w", err)
			e.mu.Unlock()
			virtLog.WithError(err).Error("start vsock fs export")
			continue
		}
		done := make(chan struct{})
		e.children[cmd] = done
		e.mu.Unlock()
		go func() {
			err := cmd.Wait()
			e.mu.Lock()
			if err != nil && !e.closed && e.failure == nil {
				e.failure = fmt.Errorf("vsock fs connection exited: %w", err)
			}
			delete(e.children, cmd)
			e.mu.Unlock()
			close(done)
			if err != nil {
				virtLog.WithError(err).Debug("vsock fs connection exited")
			}
		}()
	}
}

func (e *vsockFSExport) stop() error {
	e.mu.Lock()
	e.closed = true
	e.listener.Close()
	children := make(map[*exec.Cmd]chan struct{}, len(e.children))
	for cmd, done := range e.children {
		children[cmd] = done
		_ = cmd.Process.Kill()
	}
	e.mu.Unlock()
	<-e.acceptDone
	for _, done := range children {
		select {
		case <-done:
		case <-time.After(5 * time.Second):
			return fmt.Errorf("vsock fs process did not exit")
		}
	}
	e.mu.Lock()
	defer e.mu.Unlock()
	return e.failure
}

func (f *FilesystemShare) shareVsockFS(ctx context.Context, c *Container, m *Mount, filename string) (*SharedFile, bool, error) {
	if f.sandbox.config == nil {
		return nil, false, nil
	}
	config := &f.sandbox.config.HypervisorConfig
	if config.VsockFSDaemon == "" {
		return nil, false, nil
	}
	fc, ok := f.sandbox.hypervisor.(*firecracker)
	if !ok {
		return nil, false, nil
	}
	source, err := vsockFSDirectory(m.Source, f.sandbox.config.KubeletRootDir)
	if err != nil {
		return nil, true, err
	}
	if source == "" {
		return nil, false, nil
	}
	if fc.hybridSocketPath == "" {
		return nil, true, fmt.Errorf("vsock fs: Firecracker socket unavailable")
	}
	f.vsockFSMu.Lock()
	defer f.vsockFSMu.Unlock()
	if f.vsockFSExports == nil {
		f.vsockFSExports = make(map[string]map[string]*vsockFSExport)
	}
	if f.vsockFSExports[c.id] == nil {
		f.vsockFSExports[c.id] = make(map[string]*vsockFSExport)
	}
	if _, ok := f.vsockFSExports[c.id][m.Destination]; ok {
		return nil, true, fmt.Errorf("duplicate vsock fs destination %q", m.Destination)
	}
	if f.vsockFSNextPort < 10000 {
		f.vsockFSNextPort = 10000
	}
	f.vsockFSNextPort++
	port := f.vsockFSNextPort
	path := fmt.Sprintf("%s_%d", fc.hybridSocketPath, port)
	// Never load a host-wide diod configuration into a sandbox export.
	configPath := filepath.Join(fc.vmPath, "vsock-fs.conf")
	if err := os.WriteFile(configPath, []byte("-- Kata per-volume export; no global configuration.\n"), 0600); err != nil {
		return nil, true, err
	}
	export, err := newVsockFSExport(path, config.VsockFSDaemon, source, configPath)
	if err != nil {
		return nil, true, fmt.Errorf("vsock fs export %s: %w", source, err)
	}
	f.vsockFSExports[c.id][m.Destination] = export
	guestPath := filepath.Join(defaultKataGuestSharedDir, filename)
	f.Logger().WithField("source", source).WithField("port", port).Info("sharing directory over vsock")
	return &SharedFile{guestPath: guestPath, volumeStorages: []*grpc.Storage{vsockFSStorage(source, guestPath, port, m.ReadOnly)}}, true, nil
}

func (f *FilesystemShare) UnshareContainer(ctx context.Context, id string) error {
	f.vsockFSMu.Lock()
	exports := f.vsockFSExports[id]
	delete(f.vsockFSExports, id)
	f.vsockFSMu.Unlock()
	var first error
	for _, export := range exports {
		if err := export.stop(); err != nil && first == nil {
			first = err
		}
	}
	return first
}

func (f *FilesystemShare) cleanupRecoveredVsockFS() error {
	if f.sandbox.config == nil || f.sandbox.config.HypervisorType != FirecrackerHypervisor ||
		f.sandbox.config.HypervisorConfig.VsockFSDaemon == "" {
		return nil
	}
	root := getSandboxPath(f.sandbox.ID())
	info, err := os.Lstat(root)
	if os.IsNotExist(err) {
		return nil
	}
	if err != nil {
		return err
	}
	if !info.IsDir() {
		return fmt.Errorf("recovered vsock fs path is not a directory: %s", root)
	}
	// Reconstructed shims have no in-memory prepared state. Only remove the
	// known empty directories; rmdir rejects live mounts, symlinks and data.
	for _, path := range []string{GetSharePath(f.sandbox.ID()), getMountPath(f.sandbox.ID()), root} {
		if err := syscall.Rmdir(path); err != nil && !os.IsNotExist(err) {
			return fmt.Errorf("remove recovered vsock fs directory %s: %w", path, err)
		}
	}
	return nil
}

func (f *FilesystemShare) cleanupVsockFS(ctx context.Context) error {
	f.vsockFSMu.Lock()
	ids := make([]string, 0, len(f.vsockFSExports))
	for id := range f.vsockFSExports {
		ids = append(ids, id)
	}
	f.vsockFSMu.Unlock()
	var first error
	for _, id := range ids {
		if err := f.UnshareContainer(ctx, id); err != nil && first == nil {
			first = err
		}
	}
	return first
}
