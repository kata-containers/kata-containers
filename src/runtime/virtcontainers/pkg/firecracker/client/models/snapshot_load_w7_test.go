package models

import (
	"encoding/json"
	"testing"

	"github.com/go-openapi/strfmt"
)

// Losing network_overrides during serialization silently reconnects the source tap.
func TestW7SnapshotNetworkOverridesRoundTrip(t *testing.T) {
	raw := []byte(`{"snapshot_path":"state","mem_file_path":"memory","network_overrides":[{"iface_id":"eth0","host_dev_name":"target-tap"}]}`)
	var params SnapshotLoadParams
	if err := json.Unmarshal(raw, &params); err != nil {
		t.Fatal(err)
	}
	if err := params.Validate(strfmt.Default); err != nil {
		t.Fatal(err)
	}
	data, err := params.MarshalBinary()
	if err != nil {
		t.Fatal(err)
	}
	var got map[string]json.RawMessage
	if err := json.Unmarshal(data, &got); err != nil {
		t.Fatal(err)
	}
	if string(got["network_overrides"]) != `[{"host_dev_name":"target-tap","iface_id":"eth0"}]` && string(got["network_overrides"]) != `[{"iface_id":"eth0","host_dev_name":"target-tap"}]` {
		t.Fatalf("network mapping lost: %s", data)
	}
}

func TestW7SnapshotNetworkOverridesValidation(t *testing.T) {
	for _, tc := range []struct {
		name, mapping string
		valid         bool
	}{
		{"absent", "", true}, {"empty", `,"network_overrides":[]`, true},
		{"missing iface", `,"network_overrides":[{"host_dev_name":"tap0"}]`, false},
		{"missing tap", `,"network_overrides":[{"iface_id":"eth0"}]`, false},
		{"null item", `,"network_overrides":[null]`, false},
		{"duplicate iface", `,"network_overrides":[{"iface_id":"eth0","host_dev_name":"tap0"},{"iface_id":"eth0","host_dev_name":"tap1"}]`, false},
		{"duplicate tap", `,"network_overrides":[{"iface_id":"eth0","host_dev_name":"tap0"},{"iface_id":"eth1","host_dev_name":"tap0"}]`, false},
		{"invalid tap", `,"network_overrides":[{"iface_id":"eth0","host_dev_name":"../tap"}]`, false},
		{"long tap", `,"network_overrides":[{"iface_id":"eth0","host_dev_name":"0123456789012345"}]`, false},
		{"valid pair", `,"network_overrides":[{"iface_id":"eth0","host_dev_name":"tap0"},{"iface_id":"eth1","host_dev_name":"tap1"}]`, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var p SnapshotLoadParams
			if err := json.Unmarshal([]byte(`{"snapshot_path":"state"`+tc.mapping+`}`), &p); err != nil {
				t.Fatal(err)
			}
			if err := p.Validate(strfmt.Default); (err == nil) != tc.valid {
				t.Fatalf("valid=%v error=%v", tc.valid, err)
			}
			if tc.name == "absent" || tc.name == "empty" {
				b, _ := json.Marshal(&p)
				var m map[string]interface{}
				json.Unmarshal(b, &m)
				if _, ok := m["network_overrides"]; ok {
					t.Fatal("empty overrides change legacy request")
				}
			}
		})
	}
}
