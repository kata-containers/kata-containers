package virtcontainers

import (
	"encoding/json"
	"testing"
)

func TestW7ManifestTargetBindingDeclarations(t *testing.T) {
	raw, _ := json.Marshal(w7ManifestFixture())
	cfg := w7ConfigForBytes(t, raw)
	base := `{"sandbox_id":"target-sandbox","infra_id":"target-infra","disks":[{"role":"infra","slot":"drive-0","snapshot_key":"target-infra-snap","lease_id":"target-infra-lease","owner_id":"target-infra","device":{"major":253,"minor":20,"dm_uuid":"dm-target-infra"}},{"role":"workload","slot":"drive-1","snapshot_key":"target-workload-snap","lease_id":"target-workload-lease","owner_id":"target-session","device":{"major":253,"minor":21,"dm_uuid":"dm-target-workload"}}]}`
	for _, tc := range []struct {
		name   string
		mutate func(map[string]interface{})
		valid  bool
	}{
		{"early no workload CID", func(m map[string]interface{}) {}, true},
		{"source sandbox", func(m map[string]interface{}) { m["sandbox_id"] = "source-sandbox" }, false},
		{"source guest alias", func(m map[string]interface{}) { m["infra_id"] = "source-workload" }, false},
		{"duplicate target ID", func(m map[string]interface{}) { m["workload_id"] = "target-infra" }, false},
		{"source device alias", func(m map[string]interface{}) {
			m["disks"].([]interface{})[0].(map[string]interface{})["device"].(map[string]interface{})["minor"] = 10
		}, false},
		{"source uuid alias", func(m map[string]interface{}) {
			m["disks"].([]interface{})[0].(map[string]interface{})["device"].(map[string]interface{})["dm_uuid"] = "dm-source-workload"
		}, false},
		{"source snapshot alias", func(m map[string]interface{}) {
			m["disks"].([]interface{})[0].(map[string]interface{})["snapshot_key"] = "source-infra-snap"
		}, false},
		{"slot mismatch", func(m map[string]interface{}) {
			m["disks"].([]interface{})[0].(map[string]interface{})["slot"] = "other-slot"
		}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var data map[string]interface{}
			json.Unmarshal([]byte(base), &data)
			tc.mutate(data)
			binding, _ := json.Marshal(data)
			v, ok := interface{}(cfg).(interface{ ValidateTargetBindingDeclaration([]byte, []byte) error })
			if !ok {
				t.Fatal("missing target binding declaration validation")
			}
			err := v.ValidateTargetBindingDeclaration(raw, binding)
			if (err == nil) != tc.valid {
				t.Fatalf("valid=%v error=%v", tc.valid, err)
			}
		})
	}
}
