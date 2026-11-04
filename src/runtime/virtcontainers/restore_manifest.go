package virtcontainers

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"reflect"
	"regexp"
)

const restoreManifestVersion = 1
const maxRestoreManifestBytes = 64 * 1024

var restoreDigestPattern = regexp.MustCompile(`^sha256:[0-9a-f]{64}$`)
var restoreIDPattern = regexp.MustCompile(`^[a-zA-Z0-9_-][a-zA-Z0-9_.-]{0,127}$`)

// RestoreManifest describes immutable SOURCE artifacts only. Future CRI workload
// IDs are assigned after RunPodSandbox and belong to a separate session binding.
// All identities below are declarations, NOT proof of device/lease ownership.
type RestoreManifest struct {
	SchemaVersion   int              `json:"schema_version"`
	LogicalTemplate string           `json:"logical_template"`
	ProfileID       string           `json:"profile_id"`
	Architecture    string           `json:"architecture"`
	CPUTemplate     string           `json:"cpu_template"`
	ProfileStatus   string           `json:"status"`
	ProfileEvidence string           `json:"evidence"`
	BOM             RestoreBOM       `json:"bom"`
	Resources       RestoreResources `json:"resources"`
	Memory          RestoreObject    `json:"memory"`
	State           RestoreObject    `json:"state"`
	Source          RestoreSource    `json:"source"`
	Disks           []RestoreDisk    `json:"disks"`
}
type RestoreBOM struct {
	Firecracker string `json:"firecracker"`
	Jailer      string `json:"jailer"`
	Kernel      string `json:"kernel"`
	Rootfs      string `json:"rootfs"`
	Shim        string `json:"shim"`
	Agent       string `json:"agent"`
}
type RestoreResources struct {
	VCPUs     uint32 `json:"vcpus"`
	MemoryMiB uint64 `json:"memory_mib"`
}
type RestoreObject struct {
	Name   string `json:"name"`
	Digest string `json:"digest"`
	Size   uint64 `json:"size"`
}
type RestoreGuest struct {
	GuestID       string `json:"guest_id"`
	InitExecToken string `json:"init_exec_token"`
}
type RestoreSource struct {
	SandboxID string       `json:"sandbox_id"`
	Infra     RestoreGuest `json:"infra"`
	Workload  RestoreGuest `json:"workload"`
}

// Validate checks source identity declarations, not snapshot or device ownership.
func (s *RestoreSource) Validate() error {
	if s == nil {
		return fmt.Errorf("missing source identity")
	}
	for _, id := range []string{s.SandboxID, s.Infra.GuestID, s.Workload.GuestID, s.Infra.InitExecToken, s.Workload.InitExecToken} {
		if !restoreIDPattern.MatchString(id) {
			return fmt.Errorf("invalid source identity")
		}
	}
	if s.Infra.GuestID == s.Workload.GuestID {
		return fmt.Errorf("duplicate source identity")
	}
	return nil
}

type RestoreDeviceDeclaration struct {
	Major  uint32 `json:"major"`
	Minor  uint32 `json:"minor"`
	DMUUID string `json:"dm_uuid"`
}
type RestoreDisk struct {
	Role        string                   `json:"role"`
	Slot        string                   `json:"slot"`
	SnapshotKey string                   `json:"snapshot_key"`
	LeaseID     string                   `json:"lease_id"`
	OwnerID     string                   `json:"owner_id"`
	Device      RestoreDeviceDeclaration `json:"device"`
}

// ValidateManifestDeclaration validates only the digest-bound document. It does
// not read host paths or prove payload hashes, BOM compatibility, device stat /
// dm identity, snapshotter metadata / lease ownership, paused-window disk capture,
// flush success, network isolation, mounts, or vsock compatibility. The future
// resolver/assembler MUST prove those before loading; validation cannot enable
// restore, and failure must never fall back to cold boot.
func (c *VMRestoreConfig) ValidateManifestDeclaration(raw []byte) error {
	_, err := c.decodeManifestDeclaration(raw)
	return err
}

func (c *VMRestoreConfig) decodeManifestDeclaration(raw []byte) (*RestoreManifest, error) {
	if c == nil || !restoreDigestPattern.MatchString(c.ManifestDigest) {
		return nil, fmt.Errorf("invalid manifest digest reference")
	}
	if len(raw) == 0 || len(raw) > maxRestoreManifestBytes {
		return nil, fmt.Errorf("invalid manifest size")
	}
	sum := sha256.Sum256(raw)
	if "sha256:"+hex.EncodeToString(sum[:]) != c.ManifestDigest {
		return nil, fmt.Errorf("manifest digest mismatch")
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	if err := rejectDuplicateJSONKeys(decoder); err != nil {
		return nil, fmt.Errorf("ambiguous manifest JSON")
	}
	if _, err := decoder.Token(); err != io.EOF {
		return nil, fmt.Errorf("trailing manifest JSON")
	}
	if err := validateExactRestoreKeys(raw, reflect.TypeOf(RestoreManifest{})); err != nil {
		return nil, err
	}
	decoder = json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	var manifest RestoreManifest
	if err := decoder.Decode(&manifest); err != nil {
		return nil, fmt.Errorf("invalid manifest schema")
	}
	if err := manifest.validateDeclaration(); err != nil {
		return nil, err
	}
	if err := manifest.validateTargetCompatibility(c); err != nil {
		return nil, err
	}
	return &manifest, nil
}

// Reject duplicate keys recursively; encoding/json otherwise silently picks the
// last value, allowing producer/consumer disagreement under the same digest.
func rejectDuplicateJSONKeys(d *json.Decoder) error {
	token, err := d.Token()
	if err != nil {
		return err
	}
	delim, ok := token.(json.Delim)
	if !ok {
		return nil
	}
	if delim != '{' && delim != '[' {
		return fmt.Errorf("unexpected delimiter")
	}
	keys := map[string]bool{}
	for d.More() {
		if delim == '{' {
			key, err := d.Token()
			if err != nil {
				return err
			}
			name, ok := key.(string)
			if !ok || keys[name] {
				return fmt.Errorf("duplicate key")
			}
			keys[name] = true
		}
		if err := rejectDuplicateJSONKeys(d); err != nil {
			return err
		}
	}
	_, err = d.Token()
	return err
}

func (m *RestoreManifest) validateDeclaration() error {
	if m.SchemaVersion != restoreManifestVersion {
		return fmt.Errorf("unsupported manifest schema")
	}
	if m.LogicalTemplate == "" || m.ProfileID == "" || m.Architecture == "" || m.CPUTemplate == "" || m.ProfileStatus != "verified" || m.ProfileEvidence == "" {
		return fmt.Errorf("incomplete or unverified profile admission")
	}
	if m.Resources.VCPUs == 0 || m.Resources.MemoryMiB == 0 {
		return fmt.Errorf("missing VM resources")
	}
	for _, digest := range []string{m.BOM.Firecracker, m.BOM.Jailer, m.BOM.Kernel, m.BOM.Rootfs, m.BOM.Shim, m.BOM.Agent} {
		if !restoreDigestPattern.MatchString(digest) {
			return fmt.Errorf("invalid BOM digest")
		}
	}
	for name, obj := range map[string]RestoreObject{"memory": m.Memory, "state": m.State} {
		if obj.Name != name || obj.Size == 0 || !restoreDigestPattern.MatchString(obj.Digest) {
			return fmt.Errorf("invalid snapshot object declaration")
		}
	}
	for _, id := range []string{m.Source.SandboxID, m.Source.Infra.GuestID, m.Source.Workload.GuestID, m.Source.Infra.InitExecToken, m.Source.Workload.InitExecToken} {
		if !restoreIDPattern.MatchString(id) {
			return fmt.Errorf("invalid source identity")
		}
	}
	if m.Source.Infra.GuestID == m.Source.Workload.GuestID {
		return fmt.Errorf("duplicate source guest identity")
	}
	return m.validateDiskDeclarations()
}

func (m *RestoreManifest) validateTargetCompatibility(c *VMRestoreConfig) error {
	if c == nil || c.TargetArchitecture == "" {
		return nil
	}
	if m.Architecture != c.TargetArchitecture {
		return fmt.Errorf("manifest architecture %q does not match target %q", m.Architecture, c.TargetArchitecture)
	}
	if c.TargetCPUTemplate != "" && m.CPUTemplate != c.TargetCPUTemplate {
		return fmt.Errorf("manifest CPU template %q does not match target %q", m.CPUTemplate, c.TargetCPUTemplate)
	}
	for name, pair := range map[string][2]string{
		"firecracker": {m.BOM.Firecracker, c.TargetBOM.Firecracker},
		"jailer":      {m.BOM.Jailer, c.TargetBOM.Jailer},
		"kernel":      {m.BOM.Kernel, c.TargetBOM.Kernel},
		"rootfs":      {m.BOM.Rootfs, c.TargetBOM.Rootfs},
		"shim":        {m.BOM.Shim, c.TargetBOM.Shim},
		"agent":       {m.BOM.Agent, c.TargetBOM.Agent},
	} {
		declared, target := pair[0], pair[1]
		if target != "" && declared != target {
			return fmt.Errorf("manifest BOM %s does not match target", name)
		}
	}
	return nil
}

func (m *RestoreManifest) validateDiskDeclarations() error {
	if len(m.Disks) != 2 {
		return fmt.Errorf("exactly infra and workload disks required")
	}
	roles, slots, keys, leases, owners, devices, uuids := map[string]bool{}, map[string]bool{}, map[string]bool{}, map[string]bool{}, map[string]bool{}, map[[2]uint32]bool{}, map[string]bool{}
	for _, disk := range m.Disks {
		owner := m.Source.Infra.GuestID
		if disk.Role == "workload" {
			owner = m.Source.Workload.GuestID
		} else if disk.Role != "infra" {
			return fmt.Errorf("invalid disk role")
		}
		for _, id := range []string{disk.Slot, disk.SnapshotKey, disk.LeaseID, disk.OwnerID, disk.Device.DMUUID} {
			if !restoreIDPattern.MatchString(id) {
				return fmt.Errorf("invalid disk identity declaration")
			}
		}
		device := [2]uint32{disk.Device.Major, disk.Device.Minor}
		if disk.OwnerID != owner || disk.Device.Major == 0 {
			return fmt.Errorf("invalid disk ownership declaration")
		}
		if roles[disk.Role] || slots[disk.Slot] || keys[disk.SnapshotKey] || leases[disk.LeaseID] || owners[disk.OwnerID] || devices[device] || uuids[disk.Device.DMUUID] {
			return fmt.Errorf("duplicate disk identity declaration")
		}
		roles[disk.Role], slots[disk.Slot], keys[disk.SnapshotKey], leases[disk.LeaseID], owners[disk.OwnerID], devices[device], uuids[disk.Device.DMUUID] = true, true, true, true, true, true, true
	}
	return nil
}
