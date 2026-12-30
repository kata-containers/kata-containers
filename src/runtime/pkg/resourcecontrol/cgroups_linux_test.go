//go:build linux

// Copyright (c) 2026 Kata Containers Authors
//
// SPDX-License-Identifier: Apache-2.0
//

package resourcecontrol

import (
	"os"
	"path/filepath"
	"testing"

	cgroup2 "github.com/containerd/cgroups/v3/cgroup2"
	"github.com/stretchr/testify/assert"
)

const testCgroup2Group = "/kubepods/burstable/pod1234/kata_abcd"

// newFakeCgroup2 builds a fake cgroup2 tree for testCgroup2Group under a
// temporary mountpoint: every ancestor has an empty cgroup.subtree_control,
// and the group lists the given controllers in cgroup.controllers and has the
// cpuset files the kernel would create. It returns the LinuxCgroup, the
// group's directory and the ancestors' directories.
func newFakeCgroup2(t *testing.T, controllers string) (*LinuxCgroup, string, []string) {
	assert := assert.New(t)

	mountpoint := t.TempDir()
	ancestors := []string{
		mountpoint,
		filepath.Join(mountpoint, "kubepods"),
		filepath.Join(mountpoint, "kubepods/burstable"),
		filepath.Join(mountpoint, "kubepods/burstable/pod1234"),
	}
	groupPath := filepath.Join(mountpoint, testCgroup2Group)
	assert.NoError(os.MkdirAll(groupPath, 0o755))
	for _, dir := range ancestors {
		assert.NoError(os.WriteFile(filepath.Join(dir, "cgroup.subtree_control"), nil, 0o644))
	}
	assert.NoError(os.WriteFile(filepath.Join(groupPath, "cgroup.controllers"), []byte(controllers+"\n"), 0o644))
	for _, f := range []string{"cpuset.cpus", "cpuset.mems"} {
		assert.NoError(os.WriteFile(filepath.Join(groupPath, f), nil, 0o644))
	}

	mgr, err := cgroup2.Load(testCgroup2Group, cgroup2.WithMountpoint(mountpoint))
	assert.NoError(err)

	return &LinuxCgroup{cgroup: mgr, path: testCgroup2Group}, groupPath, ancestors
}

func assertSubtreeControl(t *testing.T, ancestors []string, expected string) {
	for _, dir := range ancestors {
		content, err := os.ReadFile(filepath.Join(dir, "cgroup.subtree_control"))
		assert.NoError(t, err)
		assert.Equal(t, expected, string(content), "subtree_control in %s", dir)
	}
}

func assertCpuset(t *testing.T, groupPath, cpus, mems string) {
	content, err := os.ReadFile(filepath.Join(groupPath, "cpuset.cpus"))
	assert.NoError(t, err)
	assert.Equal(t, cpus, string(content))

	content, err = os.ReadFile(filepath.Join(groupPath, "cpuset.mems"))
	assert.NoError(t, err)
	assert.Equal(t, mems, string(content))
}

// A cgroup v2 sandbox cgroup created without a cpuset (e.g. from a pause
// container with no cpus) only gets the cpu controller. UpdateCpuSet must
// enable the cpuset controller in its ancestors before writing cpuset.cpus,
// otherwise the kernel has no such file and the write fails with EACCES.
func TestUpdateCpuSetEnablesMissingCgroup2CpusetController(t *testing.T) {
	cg, groupPath, ancestors := newFakeCgroup2(t, "cpu")

	assert.NoError(t, cg.UpdateCpuSet("0,3-15", "0"))

	assertSubtreeControl(t, ancestors, "+cpuset")
	assertCpuset(t, groupPath, "0,3-15", "0")
}

// When the cpuset controller is already enabled, UpdateCpuSet must not write
// to the ancestors' cgroup.subtree_control.
func TestUpdateCpuSetLeavesEnabledCgroup2CpusetController(t *testing.T) {
	cg, groupPath, ancestors := newFakeCgroup2(t, "cpuset cpu")

	assert.NoError(t, cg.UpdateCpuSet("0,3-15", "0"))

	assertSubtreeControl(t, ancestors, "")
	assertCpuset(t, groupPath, "0,3-15", "0")
}

// With no cpuset or memset, UpdateCpuSet must not touch the controllers.
func TestUpdateCpuSetEmptyLeavesCgroup2ControllersAlone(t *testing.T) {
	cg, groupPath, ancestors := newFakeCgroup2(t, "cpu")

	assert.NoError(t, cg.UpdateCpuSet("", ""))

	assertSubtreeControl(t, ancestors, "")
	assertCpuset(t, groupPath, "", "")
}
