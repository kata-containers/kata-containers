package models

import (
	"fmt"
	"github.com/go-openapi/strfmt"
)

// ValidateNetworkOverrides enforces Kata's one-to-one mapping policy. This is
// stricter than Firecracker's wire schema; it does not establish CNI isolation.
// Keep this handwritten policy when regenerating models and invoke it before Load.
func ValidateNetworkOverrides(overrides []*NetworkOverride, formats strfmt.Registry) error {
	ids, taps := map[string]bool{}, map[string]bool{}
	for _, override := range overrides {
		if override == nil {
			return fmt.Errorf("nil network override")
		}
		if err := override.Validate(formats); err != nil {
			return err
		}
		if ids[*override.IfaceID] || taps[*override.HostDevName] {
			return fmt.Errorf("network overrides must be one-to-one")
		}
		ids[*override.IfaceID], taps[*override.HostDevName] = true, true
	}
	return nil
}
