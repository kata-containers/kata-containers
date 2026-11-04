// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0
//
// fc-snapshot-tool exercises the Firecracker snapshot APIs directly against a
// running microVM's API socket. It is a test harness for the PauseVM / SaveVM /
// ResumeVM implementation in the kata Go runtime (virtcontainers/fc.go), but
// deliberately does not link against the runtime: it talks the same HTTP
// protocol over the same unix socket, so it can also drive an unmodified shim.
//
// Usage:
//
//	fc-snapshot-tool -socket /run/vc/firecracker/<id>/root/run/firecracker.socket \
//	                 -jailer-root /run/vc/firecracker/<id>/root \
//	                 -mem-file /tmp/snap/memory -state-file /tmp/snap/state \
//	                 -mem-size-mb 2048 -op pause|save|restore|resume|state
package main

import (
	"bufio"
	"bytes"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"path/filepath"
)

var (
	socketPath = flag.String("socket", "", "path to the firecracker API unix socket")
	memFile    = flag.String("mem-file", "", "host path for the guest memory snapshot (op=save)")
	stateFile  = flag.String("state-file", "", "host path for the VM state snapshot (op=save)")
	memSizeMB  = flag.Int("mem-size-mb", 2048, "guest memory size in MiB (used to preallocate the memory file)")
	jailerRoot = flag.String("jailer-root", "", "host-side jailer chroot root; API paths are jail-relative, files are preallocated at <jailer-root>/<path>")
	op           = flag.String("op", "state", "operation: pause | save | restore | resume | state")
	resumePaused = flag.Bool("resume-paused", false, "op=restore: leave the restored VM paused instead of resuming it")
)

// fcRequest performs a HTTP request over the firecracker API unix socket.
func fcRequest(method, path string, body []byte) (int, []byte, error) {
	conn, err := net.Dial("unix", *socketPath)
	if err != nil {
		return 0, nil, fmt.Errorf("dial %s: %w", *socketPath, err)
	}
	defer conn.Close()

	var reqBody io.Reader
	if body != nil {
		reqBody = bytes.NewReader(body)
	}
	req, err := http.NewRequest(method, "http://localhost"+path, reqBody)
	if err != nil {
		return 0, nil, err
	}
	req.Header.Set("Content-Type", "application/json")
	if err := req.Write(conn); err != nil {
		return 0, nil, fmt.Errorf("write request: %w", err)
	}

	resp, err := http.ReadResponse(bufio.NewReader(conn), req)
	if err != nil {
		return 0, nil, fmt.Errorf("read response: %w", err)
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(resp.Body)
	if err != nil {
		return resp.StatusCode, nil, fmt.Errorf("read body: %w", err)
	}
	return resp.StatusCode, data, nil
}

func main() {
	flag.Parse()
	if *socketPath == "" {
		fmt.Fprintln(os.Stderr, "error: -socket is required")
		os.Exit(1)
	}

	var (
		status int
		body   []byte
		err    error
	)

	switch *op {
	case "state":
		status, body, err = fcRequest(http.MethodGet, "/", nil)
		if err == nil {
			fmt.Printf("instance state: %s\n", string(body))
		}

	case "pause":
		status, body, err = fcRequest(http.MethodPatch, "/vm",
			[]byte(`{"state":"Paused"}`))

	case "resume":
		status, body, err = fcRequest(http.MethodPatch, "/vm",
			[]byte(`{"state":"Resumed"}`))

	case "save":
		if *memFile == "" || *stateFile == "" {
			fmt.Fprintln(os.Stderr, "error: -mem-file and -state-file are required for op=save")
			os.Exit(1)
		}
		if err := prepareFile(hostPath(*memFile), int64(*memSizeMB)*1024*1024); err != nil {
			fmt.Fprintf(os.Stderr, "prepare mem file: %v\n", err)
			os.Exit(1)
		}
		if err := prepareFile(hostPath(*stateFile), 0); err != nil {
			fmt.Fprintf(os.Stderr, "prepare state file: %v\n", err)
			os.Exit(1)
		}
		payload := fmt.Sprintf(
			`{"mem_file_path":%q,"snapshot_path":%q,"snapshot_type":"Full"}`,
			*memFile, *stateFile)
		status, body, err = fcRequest(http.MethodPut, "/snapshot/create", []byte(payload))

	case "restore":
		// Load a snapshot previously written by op=save into this (fresh,
		// not-yet-booted) firecracker instance. -resume-paused leaves the
		// restored VM in Paused state instead of resuming it immediately.
		if *memFile == "" || *stateFile == "" {
			fmt.Fprintln(os.Stderr, "error: -mem-file and -state-file are required for op=restore")
			os.Exit(1)
		}
		for _, hp := range []string{hostPath(*memFile), hostPath(*stateFile)} {
			if _, err := os.Stat(hp); err != nil {
				fmt.Fprintf(os.Stderr, "snapshot file unavailable: %v\n", err)
				os.Exit(1)
			}
		}
		payload := fmt.Sprintf(
			`{"mem_file_path":%q,"snapshot_path":%q,"resume_vm":%t}`,
			*memFile, *stateFile, !*resumePaused)
		status, body, err = fcRequest(http.MethodPut, "/snapshot/load", []byte(payload))

	default:
		fmt.Fprintf(os.Stderr, "error: unknown op %q\n", *op)
		os.Exit(1)
	}

	if err != nil {
		fmt.Fprintf(os.Stderr, "error: %v\n", err)
		os.Exit(1)
	}
	fmt.Printf("op=%s http_status=%d body=%s\n", *op, status, string(body))
	if status >= 300 {
		os.Exit(1)
	}
}

// hostPath maps a jail-relative API path to the host-side path the tool must
// preallocate: a jailed firecracker resolves API paths inside its chroot, so
// "/tmp/fc-snap/memory" lives at <jailer-root>/tmp/fc-snap/memory on the host.
func hostPath(p string) string {
	if *jailerRoot == "" {
		return p
	}
	return filepath.Join(*jailerRoot, p)
}

// prepareFile creates (if needed) and preallocates the snapshot destination
// file, mirroring what fc.go does before PUT /snapshot/create.
func prepareFile(path string, sizeBytes int64) error {
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY, 0640)
	if err != nil {
		return fmt.Errorf("create %s: %w", path, err)
	}
	defer f.Close()

	st, err := f.Stat()
	if err != nil {
		return err
	}
	if sizeBytes > 0 && st.Size() < sizeBytes {
		if err := os.Truncate(path, sizeBytes); err != nil {
			return fmt.Errorf("truncate %s to %d: %w", path, sizeBytes, err)
		}
	}
	return nil
}
