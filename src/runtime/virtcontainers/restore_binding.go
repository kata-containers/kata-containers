package virtcontainers

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"reflect"
)

// RestoreTargetBinding is a session declaration, never part of the immutable
// source manifest. WorkloadID may be empty at RunPodSandbox. Until CreateContainer
// assigns it, the workload clone owner is a reservation, not a CRI container.
// This type neither reserves snapshots nor establishes actual ownership.
type RestoreTargetBinding struct {
	SandboxID  string        `json:"sandbox_id"`
	InfraID    string        `json:"infra_id"`
	WorkloadID string        `json:"workload_id,omitempty"`
	Disks      []RestoreDisk `json:"disks"`
}

// ValidateTargetBindingDeclaration rejects declared aliases only. The future
// session assembler must stat open device descriptors (major/minor AND dm UUID),
// validate snapshot metadata/leases and atomically transfer reservations to CRI.
// Different strings or successful validation do NOT prove distinct real devices.
func (c *VMRestoreConfig) ValidateTargetBindingDeclaration(manifest, binding []byte) error {
	source, err := c.decodeManifestDeclaration(manifest)
	if err != nil {
		return err
	}
	if len(binding) == 0 || len(binding) > maxRestoreManifestBytes {
		return fmt.Errorf("invalid binding size")
	}
	d := json.NewDecoder(bytes.NewReader(binding))
	if err := rejectDuplicateJSONKeys(d); err != nil {
		return fmt.Errorf("ambiguous binding JSON")
	}
	if _, err := d.Token(); err != io.EOF {
		return fmt.Errorf("trailing binding JSON")
	}
	if err := validateExactRestoreKeys(binding, reflect.TypeOf(RestoreTargetBinding{})); err != nil {
		return err
	}
	d = json.NewDecoder(bytes.NewReader(binding))
	d.DisallowUnknownFields()
	var target RestoreTargetBinding
	if err := d.Decode(&target); err != nil {
		return fmt.Errorf("invalid binding schema")
	}
	return target.validateDeclaration(source)
}

func (b *RestoreTargetBinding) validateDeclaration(source *RestoreManifest) error {
	ids := map[string]bool{source.Source.SandboxID: true, source.Source.Infra.GuestID: true, source.Source.Workload.GuestID: true}
	for _, id := range []string{b.SandboxID, b.InfraID} {
		if !restoreIDPattern.MatchString(id) || ids[id] {
			return fmt.Errorf("invalid or aliased target identity")
		}
		ids[id] = true
	}
	if b.WorkloadID != "" && (!restoreIDPattern.MatchString(b.WorkloadID) || ids[b.WorkloadID]) {
		return fmt.Errorf("invalid or aliased target workload identity")
	}
	if len(b.Disks) != 2 {
		return fmt.Errorf("two target disk declarations required")
	}
	// Reuse disk structural validation with the declared reservation owner until
	// a workload CID exists. There is intentionally no ownership proof here.
	workloadOwner := b.WorkloadID
	for _, disk := range b.Disks {
		if disk.Role == "workload" && workloadOwner == "" {
			workloadOwner = disk.OwnerID
		}
	}
	declaration := RestoreManifest{Source: RestoreSource{Infra: RestoreGuest{GuestID: b.InfraID}, Workload: RestoreGuest{GuestID: workloadOwner}}, Disks: b.Disks}
	if err := declaration.validateDiskDeclarations(); err != nil {
		return err
	}
	for _, target := range b.Disks {
		for _, src := range source.Disks {
			if target.Role == src.Role && target.Slot != src.Slot {
				return fmt.Errorf("target slot differs from source")
			}
			if target.SnapshotKey == src.SnapshotKey || target.LeaseID == src.LeaseID || target.OwnerID == src.OwnerID || target.Device.DMUUID == src.Device.DMUUID || (target.Device.Major == src.Device.Major && target.Device.Minor == src.Device.Minor) {
				return fmt.Errorf("target aliases source disk declaration")
			}
		}
	}
	return nil
}
