//go:build linux

package virtcontainers

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"

	httptransport "github.com/go-openapi/runtime/client"
	"github.com/go-openapi/strfmt"
	fcclient "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/firecracker/client"
	ops "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/firecracker/client/operations"
)

const (
	SnapshotLocalValidation = "LOCAL_VALIDATION"
	SnapshotNotSent         = "NOT_SENT"
	SnapshotRemoteRejected  = "REMOTE_REJECTED"
	SnapshotOutcomeUnknown  = "OUTCOME_UNKNOWN"
)

// SnapshotPhaseError exposes a stable, redacted failure to the CRI caller. An
// unknown outcome is NOT success and must not trigger transparent retries. The
// normal target CRI owner must clean up the target; never delete source artifacts.
// This is not agent Wait/Resume reconciliation or a persisted recovery journal.
type SnapshotPhaseError struct {
	Phase   string
	Outcome string
	cause   error
}

func (e *SnapshotPhaseError) Error() string {
	return fmt.Sprintf("snapshot phase=%s outcome=%s", e.Phase, e.Outcome)
}
func (e *SnapshotPhaseError) Unwrap() error { return e.cause }

// Load is a non-idempotent PUT despite its HTTP verb. A fresh HTTP/1 transport
// with keep-alive disabled avoids reused-connection retry paths; redirects must
// not replay the request. This client is scoped to Load, not normal boot/Save.
func (fc *firecracker) snapshotLoadHTTPClient() *http.Client {
	return &http.Client{
		Transport: &http.Transport{
			DisableKeepAlives: true,
			DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
				return (&net.Dialer{}).DialContext(ctx, "unix", fc.socketPath)
			},
		},
		CheckRedirect: func(_ *http.Request, _ []*http.Request) error { return http.ErrUseLastResponse },
	}
}

// Snapshot requests carry host paths and responses may contain sensitive fault
// text. Use a private swagger runtime: never toggle the shared client's Debug
// flag, even temporarily. Explicitly disable dumps (also overrides SDK env
// defaults); phase logging stays at the caller and global debug is unchanged.
func snapshotAPIClient() *fcclient.FirecrackerAPI {
	transport := httptransport.New(fcclient.DefaultHost, fcclient.DefaultBasePath, fcclient.DefaultSchemes)
	// SetDebug also mutates middleware.Debug globally; set only this unpublished instance.
	transport.Debug = false
	return fcclient.New(transport, strfmt.Default)
}

func classifySnapshotLoadError(err error) *SnapshotPhaseError {
	outcome := SnapshotOutcomeUnknown
	var dial *net.OpError
	var rejected *ops.LoadSnapshotBadRequest
	// A failed socket dial proves no request reached FC. EOF/timeouts/write or
	// response-decoding errors do not. A parsed FC 400 is explicit rejection;
	// 5xx/other responses may follow partial work and remain outcome-unknown.
	if errors.As(err, &dial) && dial.Op == "dial" {
		outcome = SnapshotNotSent
	} else if errors.As(err, &rejected) {
		outcome = SnapshotRemoteRejected
	}
	return &SnapshotPhaseError{Phase: "load", Outcome: outcome, cause: err}
}
