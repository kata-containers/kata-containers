//go:build linux

package virtcontainers

import (
	"context"
	"fmt"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"testing"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
)

// The external VMM boundary models Firecracker 1.7's observed boot-resource
// admission rule; the restore startup, file staging and API client remain real.
func TestFCStartRestoreLeavesBootResourcesUnconfigured(t *testing.T) {
	if os.Getuid() != 0 {
		t.Skip("restore rootfs staging requires mount privileges")
	}
	dir := t.TempDir()
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	launcher := filepath.Join(dir, "firecracker")
	if err := os.WriteFile(launcher, []byte(fmt.Sprintf("#!/bin/sh\nexec %q -test.run=^TestFCRestoreAPIHelperProcess$ -- \"$@\"\n", executable)), 0700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("KATA_FC_RESTORE_API_HELPER", "1")
	image := filepath.Join(dir, "guest-image")
	memory := filepath.Join(dir, "memory")
	state := filepath.Join(dir, "state")
	for _, path := range []string{image, memory, state} {
		if err := os.WriteFile(path, []byte("snapshot fixture"), 0600); err != nil {
			t.Fatal(err)
		}
	}
	fc := &firecracker{
		id:         "restore-start-test",
		vmPath:     filepath.Join(dir, "vm"),
		jailerRoot: filepath.Join(dir, "vm", "root"),
		socketPath: filepath.Join(dir, "api.sock"),
		fcConfig:   &types.FcConfig{},
		config: HypervisorConfig{
			HypervisorPath: launcher,
			ImagePath:      image,
			DisableSeLinux: true,
			CPUTemplate:    "T2",
			NumVCPUsF:      1,
			MemorySize:     128,
		},
	}
	t.Cleanup(func() {
		if fc.info.PID != 0 {
			_ = fc.StopVM(context.Background(), false)
		}
		fc.cleanupJail(context.Background())
	})
	if err := fc.StartVMForRestore(context.Background(), 5, memory, state); err != nil {
		t.Fatal(err)
	}
	if err := fc.RestoreVM(context.Background(), true); err != nil {
		t.Fatalf("fresh restore target must accept snapshot without boot-resource configuration: %v", err)
	}
	if fc.state.state != vmReady {
		t.Fatalf("loaded VM did not reach ready state: %v", fc.state.state)
	}
}

func TestFCRestoreAPIHelperProcess(t *testing.T) {
	if os.Getenv("KATA_FC_RESTORE_API_HELPER") != "1" {
		return
	}
	var socket string
	for i, arg := range os.Args {
		if arg == "--api-sock" && i+1 < len(os.Args) {
			socket = os.Args[i+1]
		}
	}
	if socket == "" {
		os.Exit(2)
	}
	listener, err := net.Listen("unix", socket)
	if err != nil {
		os.Exit(3)
	}
	configured := false
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case "/":
			fmt.Fprint(w, `{"id":"restore-start-test","state":"Not started","vmm_version":"1.7.0","app_name":"Firecracker"}`)
		case "/machine-config":
			configured = true
			w.WriteHeader(http.StatusNoContent)
		case "/snapshot/load":
			if configured {
				w.WriteHeader(http.StatusBadRequest)
				fmt.Fprint(w, `{"fault_message":"Load snapshot error: Loading a microVM snapshot not allowed after configuring boot-specific resources."}`)
				return
			}
			w.WriteHeader(http.StatusNoContent)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	})
	_ = http.Serve(listener, handler)
	os.Exit(0)
}
