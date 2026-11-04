package virtcontainers

import (
	"testing"

	httptransport "github.com/go-openapi/runtime/client"
	"github.com/go-openapi/runtime/middleware"
)

// Non-parallel: the dependency exposes middleware.Debug as a package global.
func TestW8SnapshotClientPreservesMiddlewareDebug(t *testing.T) {
	old := middleware.Debug
	defer func() { middleware.Debug = old }()
	middleware.Debug = true
	shared := httptransport.New("localhost", "/", []string{"http"})
	shared.Debug = true
	snapshotAPIClient()
	if !middleware.Debug {
		t.Fatal("snapshot client changed middleware global debug")
	}
	if !shared.Debug {
		t.Fatal("snapshot client changed shared runtime debug")
	}
}
