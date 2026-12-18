// Copyright (c) 2020 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

package resourcecontrol

import (
	"context"
	"fmt"
	"os"
	"path"
	"path/filepath"
	"strings"

	"github.com/containerd/cgroups/v3"
	cgroup1 "github.com/containerd/cgroups/v3/cgroup1"
	systemdDbus "github.com/coreos/go-systemd/v22/dbus"
	"github.com/godbus/dbus/v5"
	"github.com/opencontainers/cgroups/systemd"
	"golang.org/x/sys/unix"
)

// DefaultResourceControllerID runtime-determined location in the cgroups hierarchy.
const DefaultResourceControllerID = "/vc"

// ValidCgroupPath returns a valid cgroup path.
// see https://github.com/opencontainers/runtime-spec/blob/master/config-linux.md#cgroups-path
func ValidCgroupPath(path string, isCgroupV2 bool, systemdCgroup bool) (string, error) {
	if IsSystemdCgroup(path) {
		if isCgroupV2 {
			return filepath.Join("/", path), nil
		} else {
			return path, nil
		}
	}

	if systemdCgroup {
		return "", fmt.Errorf("malformed systemd path '%v': expected to be of form 'slice:prefix:name'", path)
	}

	// In the case of an absolute path (starting with /), the runtime MUST
	// take the path to be relative to the cgroups mount point.
	if filepath.IsAbs(path) {
		return filepath.Clean(path), nil
	}

	// In the case of a relative path (not starting with /), the runtime MAY
	// interpret the path relative to a runtime-determined location in the cgroups hierarchy.
	// clean up path and return a new path relative to DefaultResourceControllerID
	return filepath.Join(DefaultResourceControllerID, filepath.Clean("/"+path)), nil
}

func newProperty(name string, units interface{}) systemdDbus.Property {
	return systemdDbus.Property{
		Name:  name,
		Value: dbus.MakeVariant(units),
	}
}

// cgroupHierarchyPath returns the cgroup1 Path for the given cgroup path.
func cgroupHierarchyPath(path string) (cgroup1.Path, error) {
	if !IsSystemdCgroup(path) {
		return cgroup1.StaticPath(path), nil
	}

	slice, unit, err := getSliceAndUnit(path)
	if err != nil {
		return nil, err
	}

	cgroupSlicePath, _ := systemd.ExpandSlice(slice)

	return cgroup1.Slice(cgroupSlicePath, unit), nil
}

func createCgroupsSystemd(slice string, unit string, pid int) error {
	ctx := context.TODO()
	conn, err := systemdDbus.NewWithContext(ctx)
	if err != nil {
		return err
	}
	defer conn.Close()

	properties := []systemdDbus.Property{
		systemdDbus.PropDescription("cgroup " + unit),
		newProperty("DefaultDependencies", false),
		newProperty("MemoryAccounting", true),
		newProperty("CPUAccounting", true),
		newProperty("IOAccounting", true),
	}

	if strings.HasSuffix(unit, ".slice") {
		// If we create a slice, the parent is defined via a Wants=.
		properties = append(properties, systemdDbus.PropWants(slice))
	} else {
		// Otherwise it's a scope, which we put into a Slice=.
		properties = append(properties, systemdDbus.PropSlice(slice))
	}

	// Assume scopes always support delegation (supported since systemd v218).
	properties = append(properties, newProperty("Delegate", true))

	if pid != -1 {
		properties = append(properties, systemdDbus.PropPids(uint32(pid)))
	}

	ch := make(chan string)
	// https://www.freedesktop.org/wiki/Software/systemd/ControlGroupInterface/
	_, err = conn.StartTransientUnitContext(ctx, unit, "replace", properties, ch)
	if err != nil {
		return err
	}
	<-ch
	return nil
}

func getSliceAndUnit(cgroupPath string) (string, string, error) {
	parts := strings.Split(cgroupPath, ":")
	if len(parts) == 3 && strings.HasSuffix(parts[0], ".slice") {
		return parts[0], fmt.Sprintf("%s-%s.scope", parts[1], parts[2]), nil
	}

	return "", "", fmt.Errorf("Path: %s is not valid systemd's cgroups path", cgroupPath)
}

func IsCgroupV1() (bool, error) {
	if cgroups.Mode() == cgroups.Legacy || cgroups.Mode() == cgroups.Hybrid {
		return true, nil
	} else if cgroups.Mode() == cgroups.Unified {
		return false, nil
	} else {
		return false, ErrCgroupMode
	}
}

func SetThreadAffinity(threadID int, cpuSetSlice []int) error {
	unixCPUSet := unix.CPUSet{}

	for _, cpuId := range cpuSetSlice {
		unixCPUSet.Set(cpuId)
	}

	if err := unix.SchedSetaffinity(threadID, &unixCPUSet); err != nil {
		return fmt.Errorf("failed to set vcpu thread %d affinity to cpu %d: %v", threadID, cpuSetSlice, err)
	}

	return nil
}

func parseCgroupV2MountRoot(mountinfo string) string {
	lines := strings.Split(mountinfo, "\n")
	// Iterate in reverse so stacked mounts resolve to the active top mount.
	for i := len(lines) - 1; i >= 0; i-- {
		left, right, ok := strings.Cut(lines[i], " - ")
		if !ok {
			continue
		}
		rightFields := strings.Fields(right)
		if len(rightFields) == 0 || rightFields[0] != "cgroup2" {
			continue
		}
		leftFields := strings.Fields(left)
		if len(leftFields) < 5 {
			continue
		}
		if leftFields[4] == unifiedMountpoint {
			return leftFields[3]
		}
	}
	return ""
}

func resolveCgroupV2Path(procCgroup, mountRoot string) string {
	var rawRel string
	found := false
	for _, line := range strings.Split(procCgroup, "\n") {
		if after, ok := strings.CutPrefix(line, "0::"); ok {
			rawRel = strings.TrimSpace(after)
			found = true
			break
		}
	}
	if !found {
		return ""
	}

	rel := rawRel
	if mountRoot != "" && mountRoot != "/" {
		trimmedRoot := strings.TrimRight(mountRoot, "/")
		if after, ok := strings.CutPrefix(rawRel, trimmedRoot); ok && (after == "" || strings.HasPrefix(after, "/")) {
			rel = after
		}
	}

	for _, seg := range strings.Split(strings.TrimLeft(rel, "/"), "/") {
		if seg == ".." {
			return ""
		}
	}

	cleaned := path.Clean("/" + strings.TrimLeft(rel, "/"))
	return cleaned
}

// ProcCgroupV2Path returns the cgroup v2 group path (relative to /sys/fs/cgroup,
// starting with "/") for pid, or "" if it cannot be resolved safely.
func ProcCgroupV2Path(pid int) string {
	procCgroup, err := os.ReadFile(fmt.Sprintf("/proc/%d/cgroup", pid))
	if err != nil {
		return ""
	}
	var mountRoot string
	if mountinfo, err := os.ReadFile("/proc/self/mountinfo"); err == nil {
		mountRoot = parseCgroupV2MountRoot(string(mountinfo))
	}
	return resolveCgroupV2Path(string(procCgroup), mountRoot)
}

func normalizeCgroupV2Path(p string) string {
	if p == "" {
		return ""
	}
	return path.Clean("/" + strings.TrimLeft(p, "/"))
}

func isSameOrSubpath(candidate, target string) bool {
	if target == "" {
		return false
	}
	if candidate == target {
		return true
	}
	if target == "/" {
		return strings.HasPrefix(candidate, "/")
	}
	return strings.HasPrefix(candidate, target+"/")
}

// EvacuationCandidatesV2 returns ordered existing cgroup v2 paths to evacuate
// processes into before deleting cgroupPath:
//  1. originPath (the runtime's initial leaf cgroup before joining the sandbox/overhead cgroup)
//  2. ancestors of cgroupPath up to "/"
//  3. pid1Path (PID 1's cgroup v2 leaf, as fallback inside a cgroup namespace)
//
// Any candidate equal to or nested under cgroupPath or any entry in excluded is skipped.
func EvacuationCandidatesV2(cgroupPath, originPath, pid1Path string, excluded []string) []string {
	target := normalizeCgroupV2Path(cgroupPath)
	if target == "" || target == "/" {
		return nil
	}
	normExcluded := make([]string, 0, len(excluded))
	for _, ex := range excluded {
		if n := normalizeCgroupV2Path(ex); n != "" && n != "/" {
			normExcluded = append(normExcluded, n)
		}
	}

	candidates := make([]string, 0, 4)
	seen := make(map[string]struct{})
	push := func(raw string) {
		c := normalizeCgroupV2Path(raw)
		if c == "" {
			return
		}
		if isSameOrSubpath(c, target) {
			return
		}
		for _, ex := range normExcluded {
			if isSameOrSubpath(c, ex) {
				return
			}
		}
		if _, dup := seen[c]; dup {
			return
		}
		seen[c] = struct{}{}
		candidates = append(candidates, c)
	}

	push(originPath)

	if target != "" && target != "/" {
		for cur := path.Dir(target); ; cur = path.Dir(cur) {
			push(cur)
			if cur == "/" || cur == "." {
				break
			}
		}
	}

	push(pid1Path)
	return candidates
}
