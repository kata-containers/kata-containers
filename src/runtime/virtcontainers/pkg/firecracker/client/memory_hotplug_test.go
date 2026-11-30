// SPDX-License-Identifier: Apache-2.0

package client

import (
	"context"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func memoryHotplugTestClient(t *testing.T, handler http.HandlerFunc) *http.Client {
	t.Helper()
	server := httptest.NewServer(handler)
	t.Cleanup(server.Close)
	hc := server.Client()
	hc.Transport = &http.Transport{DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, "tcp", server.Listener.Addr().String())
	}}
	t.Cleanup(hc.CloseIdleConnections)
	return hc
}

func TestMemoryHotplugGet(t *testing.T) {
	const response = `{"total_size_mib":15872,"slot_size_mib":128,"block_size_mib":2,"plugged_size_mib":0,"requested_size_mib":4096}`
	for _, tt := range []struct {
		name      string
		body      string
		code      int
		wantError string
	}{
		{"explicit zero", response, 200, ""},
		{"missing plugged", strings.Replace(response, `"plugged_size_mib":0,`, "", 1), 200, "plugged_size_mib"},
		{"null plugged", strings.Replace(response, `"plugged_size_mib":0`, `"plugged_size_mib":null`, 1), 200, "plugged_size_mib"},
		{"missing requested", strings.Replace(response, `,"requested_size_mib":4096`, "", 1), 200, "requested_size_mib"},
		{"wrong type", strings.Replace(response, `"plugged_size_mib":0`, `"plugged_size_mib":"0"`, 1), 200, "plugged_size_mib"},
		{"malformed", response[:len(response)-1], 200, "decode"},
		{"unsupported", `{"fault_message":"device not configured"}`, 400, "400"},
	} {
		t.Run(tt.name, func(t *testing.T) {
			hc := memoryHotplugTestClient(t, func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodGet || r.URL.Path != "/hotplug/memory" {
					t.Errorf("unexpected request: %s %s", r.Method, r.URL.Path)
				}
				w.WriteHeader(tt.code)
				_, _ = io.WriteString(w, tt.body)
			})
			got, err := GetMemoryHotplug(context.Background(), hc)
			if tt.wantError != "" {
				if err == nil || !strings.Contains(err.Error(), tt.wantError) {
					t.Fatalf("wanted error containing %q, got %v", tt.wantError, err)
				}
				return
			}
			want := MemoryHotplugStatus{TotalSizeMiB: 15872, SlotSizeMiB: 128, BlockSizeMiB: 2, PluggedSizeMiB: 0, RequestedSizeMiB: 4096}
			if err != nil || got != want {
				t.Fatalf("GET: got %+v, %v; want %+v", got, err, want)
			}
		})
	}
}

func TestMemoryHotplugPatch(t *testing.T) {
	for _, tt := range []struct {
		name string
		code int
	}{{"accepted", 204}, {"unexpected success", 200}, {"bad request", 400}} {
		t.Run(tt.name, func(t *testing.T) {
			hc := memoryHotplugTestClient(t, func(w http.ResponseWriter, r *http.Request) {
				body, err := io.ReadAll(r.Body)
				if err != nil || r.Method != http.MethodPatch || r.URL.Path != "/hotplug/memory" || r.Header.Get("Content-Type") != "application/json" || string(body) != `{"requested_size_mib":4096}` {
					t.Errorf("unexpected request: %s %s %s %q (%v)", r.Method, r.URL.Path, r.Header.Get("Content-Type"), body, err)
				}
				w.WriteHeader(tt.code)
			})
			if err := PatchMemoryHotplug(context.Background(), hc, 4096); (err != nil) != (tt.code != 204) {
				t.Fatalf("PATCH status %d: %v", tt.code, err)
			}
		})
	}
}

func TestMemoryHotplugGetCancellation(t *testing.T) {
	started := make(chan struct{})
	done := make(chan struct{})
	hc := memoryHotplugTestClient(t, func(w http.ResponseWriter, r *http.Request) {
		close(started)
		select {
		case <-r.Context().Done():
		case <-done:
		}
	})
	defer close(done)
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	result := make(chan error, 1)
	go func() {
		_, err := GetMemoryHotplug(ctx, hc)
		result <- err
	}()
	select {
	case <-started:
	case <-ctx.Done():
		t.Fatal("request did not reach the server")
	}
	cancel()
	select {
	case err := <-result:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("want canceled request, got %v", err)
		}
	case <-time.After(time.Second):
		t.Fatal("GET did not return after cancellation")
	}
}
