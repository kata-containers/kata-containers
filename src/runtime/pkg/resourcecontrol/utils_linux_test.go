// Copyright (c) 2020 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

package resourcecontrol

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
)

func TestIsSystemdCgroup(t *testing.T) {
	assert := assert.New(t)

	tests := []struct {
		path     string
		expected bool
	}{
		{"foo.slice:kata:afhts2e5d4g5s", true},
		{"system.slice:kata:afhts2e5d4g5s", true},
		{"/kata/afhts2e5d4g5s", false},
		{"a:b:c:d", false},
		{":::", false},
		{"", false},
		{":", false},
		{"::", false},
		{":::", false},
		{"a:b", false},
		{"a:b:", false},
		{":a:b", false},
		{"@:@:@", false},
	}

	for _, t := range tests {
		assert.Equal(t.expected, IsSystemdCgroup(t.path), "invalid systemd cgroup path: %v", t.path)
	}
}

func TestValidCgroupPath(t *testing.T) {
	// test with cgroup v1
	runValidCgroupPathTest(t, false)

	// test with cgroup v2
	runValidCgroupPathTest(t, true)
}

func runValidCgroupPathTest(t *testing.T, isCgroupV2 bool) {
	assert := assert.New(t)

	for _, t := range []struct {
		path          string
		systemdCgroup bool
		error         bool
	}{
		// empty paths
		{"../../../", false, false},
		{"../", false, false},
		{".", false, false},
		{"../../../", false, false},
		{"./../", false, false},

		// valid no-systemd paths
		{"../../../foo", false, false},
		{"/../hi", false, false},
		{"/../hi/foo", false, false},
		{"o / m /../ g", false, false},
		{"/overhead/foobar", false, false},
		{"/kata/afhts2e5d4g5s", false, false},
		{"/kubepods/besteffort/podxxx-afhts2e5d4g5s/kata_afhts2e5d4g5s", false, false},
		{"/sys/fs/cgroup/cpu/sandbox/kata_foobar", false, false},
		{"kata_overhead/afhts2e5d4g5s", false, false},

		// invalid systemd paths
		{"o / m /../ g", true, true},
		{"slice:kata", true, true},
		{"a:b:c:d", true, true},
		{":::", true, true},
		{"", true, true},
		{":", true, true},
		{"::", true, true},
		{":::", true, true},
		{"a:b", true, true},
		{"a:b:", true, true},
		{":a:b", true, true},
		{"@:@:@", true, true},

		// valid systemd paths
		{"x.slice:kata:55555", true, false},
		{"system.slice:kata:afhts2e5d4g5s", true, false},
	} {
		path, err := ValidCgroupPath(t.path, isCgroupV2, t.systemdCgroup)
		if t.error {
			assert.Error(err)
			continue
		} else {
			assert.NoError(err)
		}

		if filepath.IsAbs(t.path) {
			cleanPath := filepath.Dir(filepath.Clean(t.path))
			assert.True(strings.HasPrefix(path, cleanPath),
				"%v should have prefix %v", path, cleanPath)
		} else if t.systemdCgroup {
			if isCgroupV2 {
				assert.Equal(filepath.Join("/", t.path), path)
			} else {
				assert.Equal(t.path, path)
			}
		} else {
			assert.True(
				strings.HasPrefix(path, DefaultResourceControllerID),
				"%v should have prefix /%v", path, DefaultResourceControllerID)
		}
	}
}

func TestDeviceToCgroupDeviceRule(t *testing.T) {
	assert := assert.New(t)

	f, err := os.CreateTemp("", "device")
	assert.NoError(err)
	f.Close()

	// fail: regular file to device
	dev, err := DeviceToCgroupDeviceRule(f.Name())
	assert.Error(err)
	assert.Nil(dev)

	// fail: no such file
	os.Remove(f.Name())
	dev, err = DeviceToCgroupDeviceRule(f.Name())
	assert.Error(err)
	assert.Nil(dev)

	devPath := "/dev/null"
	if _, err := os.Stat(devPath); os.IsNotExist(err) {
		t.Skipf("no such device: %v", devPath)
		return
	}
	dev, err = DeviceToCgroupDeviceRule(devPath)
	assert.NoError(err)
	assert.NotNil(dev)
	assert.Equal(rune(dev.Type), 'c')
	assert.NotZero(dev.Major)
	assert.NotZero(dev.Minor)
	assert.NotEmpty(dev.Permissions)
	assert.True(dev.Allow)
}

func TestDeviceToLinuxDevice(t *testing.T) {
	assert := assert.New(t)

	devPath := "/dev/null"
	if _, err := os.Stat(devPath); os.IsNotExist(err) {
		t.Skipf("no such device: %v", devPath)
		return
	}
	dev, err := DeviceToLinuxDevice(devPath)
	assert.NoError(err)
	assert.NotNil(dev)
	assert.Equal(dev.Type, "c")
	assert.NotNil(dev.Major)
	assert.NotZero(*dev.Major)
	assert.NotNil(dev.Minor)
	assert.NotZero(*dev.Minor)
	assert.NotEmpty(dev.Access)
	assert.True(dev.Allow)
}

func TestParseCgroupV2MountRoot(t *testing.T) {
	assert := assert.New(t)

	tests := []struct {
		name      string
		mountinfo string
		expected  string
	}{
		{
			name:      "standard root",
			mountinfo: "29 24 0:25 / /sys/fs/cgroup rw,nosuid - cgroup2 cgroup2 rw\n",
			expected:  "/",
		},
		{
			name:      "bind mounted subtree",
			mountinfo: "42 30 0:25 /kubepods/pod1 /sys/fs/cgroup rw,nosuid - cgroup2 cgroup2 rw\n",
			expected:  "/kubepods/pod1",
		},
		{
			name: "stacked mounts pick topmost",
			mountinfo: "29 24 0:25 / /sys/fs/cgroup rw,nosuid - cgroup2 cgroup2 rw\n" +
				"42 30 0:25 /kubepods/pod1 /sys/fs/cgroup rw,nosuid - cgroup2 cgroup2 rw\n",
			expected: "/kubepods/pod1",
		},
		{
			name:      "v1 only",
			mountinfo: "29 24 0:25 / /sys/fs/cgroup/memory rw - cgroup cgroup rw,memory\n",
			expected:  "",
		},
		{
			name:      "malformed line",
			mountinfo: "malformed line without separator\n",
			expected:  "",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			assert.Equal(tt.expected, parseCgroupV2MountRoot(tt.mountinfo))
		})
	}
}

func TestResolveCgroupV2Path(t *testing.T) {
	assert := assert.New(t)

	tests := []struct {
		name       string
		procCgroup string
		mountRoot  string
		expected   string
	}{
		{
			name:       "systemd service",
			procCgroup: "0::/system.slice/containerd.service\n",
			mountRoot:  "/",
			expected:   "/system.slice/containerd.service",
		},
		{
			name:       "root cgroup",
			procCgroup: "0::/\n",
			mountRoot:  "/",
			expected:   "/",
		},
		{
			name:       "dind init",
			procCgroup: "0::/init\n",
			mountRoot:  "/",
			expected:   "/init",
		},
		{
			name:       "bind mount subpath",
			procCgroup: "0::/kubepods/pod1/init\n",
			mountRoot:  "/kubepods/pod1",
			expected:   "/init",
		},
		{
			name:       "bind mount exact root",
			procCgroup: "0::/kubepods/pod1\n",
			mountRoot:  "/kubepods/pod1",
			expected:   "/",
		},
		{
			name:       "bind mount prefix not boundary",
			procCgroup: "0::/kubepods/pod10/init\n",
			mountRoot:  "/kubepods/pod1",
			expected:   "/kubepods/pod10/init",
		},
		{
			name:       "outside cgroupns rejected",
			procCgroup: "0::/../../host.slice\n",
			mountRoot:  "/",
			expected:   "",
		},
		{
			name:       "v1 only",
			procCgroup: "12:memory:/kubepods\n",
			mountRoot:  "/",
			expected:   "",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			assert.Equal(tt.expected, resolveCgroupV2Path(tt.procCgroup, tt.mountRoot))
		})
	}
}

func TestEvacuationCandidatesV2(t *testing.T) {
	assert := assert.New(t)

	// Origin leaf comes first, followed by ancestors up to "/", then PID 1 leaf.
	// Excluded sandbox and overhead paths (and their subtrees) are filtered out.
	candidates := EvacuationCandidatesV2(
		"/pod/kata_sb",
		"/system.slice/containerd.service",
		"/init",
		[]string{"/pod/kata_sb", "/kata_overhead/sb"},
	)
	assert.Equal([]string{
		"/system.slice/containerd.service",
		"/pod",
		"/",
		"/init",
	}, candidates)

	// Origin inside excluded overhead cgroup is skipped.
	candidates = EvacuationCandidatesV2(
		"/pod/kata_sb",
		"/kata_overhead/sb/sub",
		"/init",
		[]string{"/pod/kata_sb", "/kata_overhead/sb"},
	)
	assert.Equal([]string{
		"/pod",
		"/",
		"/init",
	}, candidates)

	// Duplicate origin == pid1 is deduplicated while preserving priority.
	candidates = EvacuationCandidatesV2(
		"/pod/kata_sb",
		"/init",
		"/init",
		[]string{"/pod/kata_sb"},
	)
	assert.Equal([]string{
		"/init",
		"/pod",
		"/",
	}, candidates)

	// Root "/" in excluded must not wipe out valid targets, and evacuating "/" yields nil.
	candidates = EvacuationCandidatesV2(
		"/kata_overhead/sb",
		"/system.slice/containerd.service",
		"/init",
		[]string{"/", "/pod/kata_sb"},
	)
	assert.Contains(candidates, "/system.slice/containerd.service")
	assert.Empty(EvacuationCandidatesV2("/", "/system.slice/containerd.service", "/init", nil))
}
