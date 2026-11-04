package virtcontainers

import (
	"context"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/sirupsen/logrus"
	logtest "github.com/sirupsen/logrus/hooks/test"
)

func w7RestoreFC(t *testing.T) *firecracker {
	t.Helper()
	// Keep unix sun_path below 108 bytes even under the private build TMPDIR.
	dir, err := os.MkdirTemp("", "w7-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	fc := &firecracker{socketPath: filepath.Join(dir, "api.sock"), config: HypervisorConfig{MemoryPath: filepath.Join(dir, "memory"), DevicesStatePath: filepath.Join(dir, "state")}}
	fc.state.set(cfReady)
	for _, p := range []string{fc.config.MemoryPath, fc.config.DevicesStatePath} {
		if err := os.WriteFile(p, []byte("snapshot"), 0600); err != nil {
			t.Fatal(err)
		}
	}
	return fc
}
func w7RestoreServer(t *testing.T, fc *firecracker, handler http.HandlerFunc) {
	t.Helper()
	l, err := net.Listen("unix", fc.socketPath)
	if err != nil {
		t.Fatal(err)
	}
	server := &http.Server{Handler: handler}
	go server.Serve(l)
	t.Cleanup(func() { server.Close() })
}
func TestW7SnapshotSourcePhaseLogs(t *testing.T) {
	fc := w7RestoreFC(t)
	old := virtLog
	logger, hook := logtest.NewNullLogger()
	logger.SetLevel(logrus.InfoLevel)
	virtLog = logrus.NewEntry(logger)
	defer func() { virtLog = old }()
	w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(204) })
	for _, call := range []func() error{func() error { return fc.PauseVM(context.Background()) }, fc.SaveVM, func() error { return fc.ResumeVM(context.Background()) }} {
		if err := call(); err != nil {
			t.Fatal(err)
		}
	}
	seen := map[string]bool{}
	for _, entry := range hook.AllEntries() {
		if phase, ok := entry.Data["phase"].(string); ok {
			seen[phase] = true
		}
	}
	for _, phase := range []string{"pause", "save", "vm-resume"} {
		if !seen[phase] {
			t.Errorf("missing source phase %s", phase)
		}
	}
}

func TestW7LoadOutcomeUnknownBlocksRetry(t *testing.T) {
	fc := w7RestoreFC(t)
	var calls int32
	w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) {
		io.Copy(io.Discard, r.Body)
		atomic.AddInt32(&calls, 1)
		conn, _, err := w.(http.Hijacker).Hijack()
		if err == nil {
			conn.Close()
		}
	})
	for i := 0; i < 2; i++ {
		err := fc.RestoreVM(context.Background(), false)
		if err == nil || !strings.Contains(err.Error(), "OUTCOME_UNKNOWN") {
			t.Fatalf("expected unknown failure, got %v", err)
		}
	}
	if n := atomic.LoadInt32(&calls); n != 1 {
		t.Fatalf("blind Load retry: requests=%d", n)
	}
}
func TestW7LoadLocalFailureDoesNotPoison(t *testing.T) {
	fc := w7RestoreFC(t)
	os.Remove(fc.config.MemoryPath)
	err := fc.RestoreVM(context.Background(), false)
	if err == nil || !strings.Contains(err.Error(), "LOCAL_VALIDATION") {
		t.Fatalf("local failure classification: %v", err)
	}
	os.WriteFile(fc.config.MemoryPath, []byte("snapshot"), 0600)
	w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(204) })
	if err := fc.RestoreVM(context.Background(), false); err != nil {
		t.Fatalf("local failure poisoned target: %v", err)
	}
}
func TestW7LoadNotSentDoesNotPoison(t *testing.T) {
	fc := w7RestoreFC(t)
	err := fc.RestoreVM(context.Background(), false)
	if err == nil || !strings.Contains(err.Error(), "NOT_SENT") {
		t.Fatalf("dial failure classification: %v", err)
	}
	w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(204) })
	if err := fc.RestoreVM(context.Background(), false); err != nil {
		t.Fatalf("not-sent failure poisoned target: %v", err)
	}
}
func TestW7LoadDoesNotFollowRedirect(t *testing.T) {
	fc := w7RestoreFC(t)
	var calls int32
	w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) {
		atomic.AddInt32(&calls, 1)
		if r.URL.Path == "/snapshot/load" {
			w.Header().Set("Location", "/retry")
			w.WriteHeader(307)
			return
		}
		w.WriteHeader(204)
	})
	err := fc.RestoreVM(context.Background(), false)
	if err == nil {
		t.Error("redirect reported load success")
	}
	if n := atomic.LoadInt32(&calls); n != 1 {
		t.Fatalf("HTTP layer replayed Load: %d requests", n)
	}
}

func TestW7LoadRedirectAndAmbiguousResponse(t *testing.T) {
	for _, status := range []int{307, 308} {
		t.Run(http.StatusText(status), func(t *testing.T) {
			fc := w7RestoreFC(t)
			var original, target int32
			destination := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { atomic.AddInt32(&target, 1); w.WriteHeader(204) }))
			defer destination.Close()
			w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) {
				atomic.AddInt32(&original, 1)
				w.Header().Set("Location", destination.URL)
				w.Header().Set("Set-Cookie", "private-cookie=value")
				w.WriteHeader(status)
			})
			for i := 0; i < 2; i++ {
				err := fc.RestoreVM(context.Background(), false)
				if err == nil || !strings.Contains(err.Error(), "OUTCOME_UNKNOWN") {
					t.Fatalf("redirect outcome: %v", err)
				}
			}
			if atomic.LoadInt32(&original) != 1 || atomic.LoadInt32(&target) != 0 {
				t.Fatal("redirect replay or target request could propagate body/cookie/auth")
			}
		})
	}
	t.Run("malformed 400", func(t *testing.T) {
		fc := w7RestoreFC(t)
		w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(400)
			io.WriteString(w, `{"fault_message":`)
		})
		err := fc.RestoreVM(context.Background(), false)
		if err == nil || !strings.Contains(err.Error(), "OUTCOME_UNKNOWN") {
			t.Fatalf("malformed response outcome: %v", err)
		}
	})
	t.Run("cancel after send", func(t *testing.T) {
		fc := w7RestoreFC(t)
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()
		w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) {
			io.Copy(io.Discard, r.Body)
			cancel()
			<-r.Context().Done()
		})
		err := fc.RestoreVM(ctx, false)
		if err == nil || !strings.Contains(err.Error(), "OUTCOME_UNKNOWN") {
			t.Fatalf("sent cancellation outcome: %v", err)
		}
	})
}

func TestW7LoadRemoteRejection(t *testing.T) {
	fc := w7RestoreFC(t)
	w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(400)
		io.WriteString(w, `{"fault_message":"private-nonce"}`)
	})
	err := fc.RestoreVM(context.Background(), false)
	if err == nil || !strings.Contains(err.Error(), "REMOTE_REJECTED") || strings.Contains(err.Error(), "private-nonce") {
		t.Fatalf("unsafe rejection error: %v", err)
	}
}
