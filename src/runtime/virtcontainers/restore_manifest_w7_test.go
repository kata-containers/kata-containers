package virtcontainers

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"strings"
	"testing"
)

func w7ManifestFixture() map[string]interface{} {
	digest := "sha256:" + strings.Repeat("a", 64)
	return map[string]interface{}{
		"schema_version": 1,
			"logical_template": "firecracker-x86-v1",
			"profile_id": "intel-t2-v1",
			"architecture": "amd64",
			"cpu_template": "T2",
			"status": "verified",
			"evidence": "sha256:evidence",
		"bom":            map[string]interface{}{"firecracker": digest, "jailer": digest, "kernel": digest, "rootfs": digest, "shim": digest, "agent": digest},
		"resources":      map[string]interface{}{"vcpus": 2, "memory_mib": 2080},
		"memory":         map[string]interface{}{"name": "memory", "digest": digest, "size": 2181038080},
		"state":          map[string]interface{}{"name": "state", "digest": "sha256:" + strings.Repeat("b", 64), "size": 4096},
		"source":         map[string]interface{}{"sandbox_id": "source-sandbox", "infra": map[string]interface{}{"guest_id": "source-infra", "init_exec_token": "infra-init"}, "workload": map[string]interface{}{"guest_id": "source-workload", "init_exec_token": "workload-init"}},
		"disks": []interface{}{
			map[string]interface{}{"role": "infra", "slot": "drive-0", "snapshot_key": "source-infra-snap", "lease_id": "source-infra-lease", "owner_id": "source-infra", "device": map[string]interface{}{"major": 253, "minor": 10, "dm_uuid": "dm-source-infra"}},
			map[string]interface{}{"role": "workload", "slot": "drive-1", "snapshot_key": "source-workload-snap", "lease_id": "source-workload-lease", "owner_id": "source-workload", "device": map[string]interface{}{"major": 253, "minor": 11, "dm_uuid": "dm-source-workload"}},
		},
	}
}

func w7ConfigForBytes(t *testing.T, raw []byte) *VMRestoreConfig {
	t.Helper()
	sum := sha256.Sum256(raw)
	data, _ := json.Marshal(map[string]string{"ManifestDigest": "sha256:" + hex.EncodeToString(sum[:])})
	var config VMRestoreConfig
	if err := json.Unmarshal(data, &config); err != nil {
		t.Fatal(err)
	}
	return &config
}

func w7ValidateDeclaration(t *testing.T, config *VMRestoreConfig, raw []byte) error {
	t.Helper()
	validator, ok := interface{}(config).(interface{ ValidateManifestDeclaration([]byte) error })
	if !ok {
		t.Fatal("VMRestoreConfig lacks digest-bound manifest declaration validator")
	}
	return validator.ValidateManifestDeclaration(raw)
}

func TestW7ManifestDeclaration(t *testing.T) {
	cases := []struct {
		name   string
		mutate func(map[string]interface{})
		valid  bool
	}{
		{"source only no future CID", func(m map[string]interface{}) {}, true},
		{"unknown schema", func(m map[string]interface{}) { m["schema_version"] = 2 }, false},
		{"unknown field", func(m map[string]interface{}) { m["host_path"] = "/etc/shadow" }, false},
		{"absolute object", func(m map[string]interface{}) { m["memory"].(map[string]interface{})["name"] = "/tmp/memory" }, false},
		{"traversal object", func(m map[string]interface{}) { m["state"].(map[string]interface{})["name"] = "../state" }, false},
		{"corrupt payload digest", func(m map[string]interface{}) { m["memory"].(map[string]interface{})["digest"] = "sha256:bad" }, false},
		{"zero size", func(m map[string]interface{}) { m["memory"].(map[string]interface{})["size"] = 0 }, false},
		{"missing bom", func(m map[string]interface{}) { delete(m["bom"].(map[string]interface{}), "agent") }, false},
		{"zero cpu", func(m map[string]interface{}) { m["resources"].(map[string]interface{})["vcpus"] = 0 }, false},
		{"missing disk", func(m map[string]interface{}) { m["disks"] = m["disks"].([]interface{})[:1] }, false},
		{"duplicate slot", func(m map[string]interface{}) {
			ds := m["disks"].([]interface{})
			ds[1].(map[string]interface{})["slot"] = "drive-0"
		}, false},
		{"duplicate owner", func(m map[string]interface{}) {
			ds := m["disks"].([]interface{})
			ds[1].(map[string]interface{})["owner_id"] = "source-infra"
		}, false},
		{"duplicate snapshot", func(m map[string]interface{}) {
			ds := m["disks"].([]interface{})
			ds[1].(map[string]interface{})["snapshot_key"] = "source-infra-snap"
		}, false},
		{"duplicate guest ID", func(m map[string]interface{}) {
			m["source"].(map[string]interface{})["workload"].(map[string]interface{})["guest_id"] = "source-infra"
		}, false},
		{"device alias different uuid", func(m map[string]interface{}) {
			ds := m["disks"].([]interface{})
			ds[1].(map[string]interface{})["device"].(map[string]interface{})["minor"] = 10
		}, false},
		{"device alias different minor", func(m map[string]interface{}) {
			ds := m["disks"].([]interface{})
			ds[1].(map[string]interface{})["device"].(map[string]interface{})["dm_uuid"] = "dm-source-infra"
		}, false},
		{"missing init token", func(m map[string]interface{}) {
			delete(m["source"].(map[string]interface{})["workload"].(map[string]interface{}), "init_exec_token")
		}, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			m := w7ManifestFixture()
			tc.mutate(m)
			raw, _ := json.Marshal(m)
			err := w7ValidateDeclaration(t, w7ConfigForBytes(t, raw), raw)
			if (err == nil) != tc.valid {
				t.Fatalf("valid=%v error=%v", tc.valid, err)
			}
		})
	}
}

func TestW7ManifestDigestAndStrictJSON(t *testing.T) {
	raw, _ := json.Marshal(w7ManifestFixture())
	cfg := w7ConfigForBytes(t, raw)
	if err := w7ValidateDeclaration(t, cfg, append(raw, ' ')); err == nil {
		t.Fatal("accepted digest mismatch")
	}
	for _, bad := range [][]byte{append(raw, []byte(` {}`)...), []byte(`{"schema_version":1,"schema_version":2}`), []byte(`null`)} {
		if err := w7ValidateDeclaration(t, w7ConfigForBytes(t, bad), bad); err == nil {
			t.Fatal("accepted ambiguous JSON")
		}
	}
	pathConfig := &VMRestoreConfig{}
	json.Unmarshal([]byte(`{"ManifestDigest":"/tmp/manifest.json"}`), pathConfig)
	if err := w7ValidateDeclaration(t, pathConfig, raw); err == nil {
		t.Fatal("accepted path annotation")
	}
}

func TestW7ManifestRestoreUsesConsumerPath(t *testing.T) {
	raw, _ := json.Marshal(w7ManifestFixture())
	cfg := w7ConfigForBytes(t, raw)
	s := &Sandbox{config: &SandboxConfig{HypervisorType: FirecrackerHypervisor, RestoreConfig: cfg}}
	err := s.restoreVM(context.Background(), nil)
	if err == nil || strings.Contains(err.Error(), "manifest restore consumer is not enabled") {
		t.Fatalf("manifest request still uses the disabled-consumer guard: %v", err)
	}
}
