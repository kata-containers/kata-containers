// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0

//go:build linux

package sparsediff

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/stretchr/testify/require"
)

// A path on the filesystem root mount ("/") is not behind a bind mount, so no
// sibling remap is produced (FICLONE would be attempted directly by callers).
func TestSiblingSameMountPathRootMount(t *testing.T) {
	dir := t.TempDir() // typically on the same fs as / but a normal subdir
	_, ok := siblingSameMountPath(filepath.Join(dir, "f"))
	// Either not a bind (ok=false) or resolved to a different path; never the
	// same path twice.
	if ok {
		got, _ := siblingSameMountPath(filepath.Join(dir, "f"))
		require.NotEqual(t, filepath.Join(dir, "f"), got)
	}
}

// StageOrCopy must always produce a destination whose content equals the
// source, whether it cloned or fell back to a sparse copy.
func TestStageOrCopyContentEquality(t *testing.T) {
	dir := t.TempDir()
	src := filepath.Join(dir, "src")
	// sparse-ish content with a hole in the middle
	f, err := os.Create(src)
	require.NoError(t, err)
	_, err = f.WriteString("HEAD")
	require.NoError(t, err)
	_, err = f.Seek(1024*1024, 0)
	require.NoError(t, err)
	_, err = f.WriteString("TAIL")
	require.NoError(t, err)
	require.NoError(t, f.Close())

	dst := filepath.Join(dir, "dst")
	n, cloned, err := StageOrCopy(src, dst)
	require.NoError(t, err)
	t.Logf("StageOrCopy: cloned=%v copied=%d", cloned, n)

	want, err := os.ReadFile(src)
	require.NoError(t, err)
	got, err := os.ReadFile(dst)
	require.NoError(t, err)
	require.Equal(t, want, got)
}

// cloneFile on the same filesystem must reproduce content and be independent
// (writes to the clone must not affect the source).
func TestCloneFileIndependence(t *testing.T) {
	dir := t.TempDir()
	src := filepath.Join(dir, "src")
	require.NoError(t, os.WriteFile(src, []byte("original-content"), 0644))
	dst := filepath.Join(dir, "dst")
	if err := cloneFile(src, dst); err != nil {
		t.Skipf("FICLONE unsupported on this fs: %v", err)
	}
	// mutate clone
	require.NoError(t, os.WriteFile(dst, []byte("mutated"), 0644))
	b, _ := os.ReadFile(src)
	require.Equal(t, "original-content", string(b), "source must be unaffected by clone writes")
}
