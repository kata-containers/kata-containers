package virtcontainers

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"strings"
	"testing"

	"github.com/sirupsen/logrus"
	logtest "github.com/sirupsen/logrus/hooks/test"
)

func TestW8ManifestExactSchemaKeys(t *testing.T) {
	m := w7ManifestFixture()
	m["schema_version"] = 2
	raw, _ := json.Marshal(m)
	raw = append(raw[:len(raw)-1], []byte(`,"SCHEMA_VERSION":1}`)...)
	if err := w7ConfigForBytes(t, raw).ValidateManifestDeclaration(raw); err == nil {
		t.Error("accepted trailing version alias overriding unknown schema")
	}
	for _, tc := range []struct {
		name   string
		mutate func(map[string]interface{})
	}{
		{"version override", func(m map[string]interface{}) { m["schema_version"] = 2; m["SCHEMA_VERSION"] = 1 }},
		{"nested alias", func(m map[string]interface{}) {
			m["source"].(map[string]interface{})["infra"].(map[string]interface{})["GUEST_ID"] = "overridden"
		}},
		{"sole uppercase key", func(m map[string]interface{}) { m["SCHEMA_VERSION"] = m["schema_version"]; delete(m, "schema_version") }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			m := w7ManifestFixture()
			tc.mutate(m)
			raw, _ := json.Marshal(m)
			cfg := w7ConfigForBytes(t, raw)
			if err := cfg.ValidateManifestDeclaration(raw); err == nil {
				t.Fatal("accepted non-exact schema key")
			}
		})
	}
}

func TestW8BindingExactSchemaKeys(t *testing.T) {
	raw, _ := json.Marshal(w7ManifestFixture())
	cfg := w7ConfigForBytes(t, raw)
	b := RestoreTargetBinding{SandboxID: "target-sandbox", InfraID: "target-infra", Disks: []RestoreDisk{
		{Role: "infra", Slot: "drive-0", SnapshotKey: "target-i", LeaseID: "lease-i", OwnerID: "target-infra", Device: RestoreDeviceDeclaration{Major: 253, Minor: 20, DMUUID: "dm-target-i"}},
		{Role: "workload", Slot: "drive-1", SnapshotKey: "target-w", LeaseID: "lease-w", OwnerID: "reservation", Device: RestoreDeviceDeclaration{Major: 253, Minor: 21, DMUUID: "dm-target-w"}},
	}}
	for _, nested := range []bool{false, true} {
		t.Run(map[bool]string{false: "top", true: "nested"}[nested], func(t *testing.T) {
			data, _ := json.Marshal(b)
			var m map[string]interface{}
			json.Unmarshal(data, &m)
			if nested {
				m["disks"].([]interface{})[0].(map[string]interface{})["device"].(map[string]interface{})["MAJOR"] = 253
			} else {
				m["SANDBOX_ID"] = "another-target"
			}
			data, _ = json.Marshal(m)
			if err := cfg.ValidateTargetBindingDeclaration(raw, data); err == nil {
				t.Fatal("accepted binding case alias")
			}
		})
	}
}

func TestW8SnapshotDebugRedaction(t *testing.T) {
	fc := w7RestoreFC(t)
	old := virtLog
	logger, hook := logtest.NewNullLogger()
	logger.SetLevel(logrus.DebugLevel)
	virtLog = logrus.NewEntry(logger)
	defer func() { virtLog = old }()
	w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.Header().Set("X-Private", "secret-header-w8")
		w.WriteHeader(400)
		io.WriteString(w, `{"fault_message":"secret-nonce-w8"}`)
	})
	if err := fc.RestoreVM(context.Background(), false); err == nil {
		t.Fatal("expected rejection")
	}
	phase := false
	for _, entry := range hook.AllEntries() {
		text, _ := entry.String()
		for _, secret := range []string{"secret-nonce-w8", "secret-header-w8", fc.config.MemoryPath, fc.config.DevicesStatePath} {
			if strings.Contains(text, secret) {
				t.Errorf("sensitive snapshot data in debug logs")
			}
		}
		if entry.Data["phase"] == "load" {
			phase = true
		}
	}
	if !phase {
		t.Fatal("missing load phase log")
	}
	if logger.GetLevel() != logrus.DebugLevel {
		t.Fatal("global debug changed")
	}
}
