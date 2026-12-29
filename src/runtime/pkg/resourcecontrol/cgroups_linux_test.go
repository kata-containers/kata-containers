//go:build linux

// Copyright (c) 2026 Kata Containers
//
// SPDX-License-Identifier: Apache-2.0
//

package resourcecontrol

import (
	"os"
	"path/filepath"
	"testing"

	cgroupsv2 "github.com/containerd/cgroups/v3/cgroup2"
	"github.com/stretchr/testify/require"
)

func TestEvacuateSelfFromCgroupV2(t *testing.T) {
	tests := []struct {
		name        string
		scopeProcs  string
		wantRootPID string
		wantScope   string
	}{
		{
			name:        "pid in scope",
			scopeProcs:  "1234\n5678\n",
			wantRootPID: "1234",
			wantScope:   "1234\n5678\n",
		},
		{
			name:        "pid outside scope",
			scopeProcs:  "5678\n",
			wantRootPID: "",
			wantScope:   "5678\n",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mountpoint := t.TempDir()
			scopePath := filepath.Join(mountpoint, "scope")
			require.NoError(t, os.Mkdir(scopePath, 0o755))
			require.NoError(t, os.WriteFile(filepath.Join(mountpoint, "cgroup.procs"), nil, 0o644))
			require.NoError(t, os.WriteFile(filepath.Join(scopePath, "cgroup.procs"), []byte(tt.scopeProcs), 0o644))

			cg, err := cgroupsv2.Load("/scope", cgroupsv2.WithMountpoint(mountpoint))
			require.NoError(t, err)
			require.NoError(t, evacuateSelfFromCgroupV2(mountpoint, cg, 1234))

			rootProcs, err := os.ReadFile(filepath.Join(mountpoint, "cgroup.procs"))
			require.NoError(t, err)
			require.Equal(t, tt.wantRootPID, string(rootProcs))
			scopeProcs, err := os.ReadFile(filepath.Join(scopePath, "cgroup.procs"))
			require.NoError(t, err)
			require.Equal(t, tt.wantScope, string(scopeProcs))
		})
	}
}

func TestEvacuateSelfFromCgroupV2MissingScope(t *testing.T) {
	mountpoint := t.TempDir()
	require.NoError(t, os.WriteFile(filepath.Join(mountpoint, "cgroup.procs"), nil, 0o644))

	cg, err := cgroupsv2.Load("/missing-scope", cgroupsv2.WithMountpoint(mountpoint))
	require.NoError(t, err)
	require.NoError(t, evacuateSelfFromCgroupV2(mountpoint, cg, 1234))
}

func TestDeleteCgroupV2AfterSystemd(t *testing.T) {
	t.Run("scope already removed", func(t *testing.T) {
		mountpoint := t.TempDir()
		cg, err := cgroupsv2.Load("/removed-scope", cgroupsv2.WithMountpoint(mountpoint))
		require.NoError(t, err)
		require.NoError(t, deleteCgroupV2AfterSystemd(cg))
	})

	t.Run("scope still has tasks", func(t *testing.T) {
		mountpoint := t.TempDir()
		scopePath := filepath.Join(mountpoint, "scope")
		require.NoError(t, os.Mkdir(scopePath, 0o755))
		require.NoError(t, os.WriteFile(filepath.Join(scopePath, "cgroup.procs"), []byte("1234\n"), 0o644))

		cg, err := cgroupsv2.Load("/scope", cgroupsv2.WithMountpoint(mountpoint))
		require.NoError(t, err)
		require.Error(t, deleteCgroupV2AfterSystemd(cg))
	})
}
