// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package containerdshim

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	"github.com/containerd/containerd/archive"
	"github.com/stretchr/testify/require"
)

func TestCheckpointCopyRejectsEmptySnapshot(t *testing.T) {
	source := filepath.Join(t.TempDir(), "memory")
	require.NoError(t, os.WriteFile(source, nil, 0o600))
	destination := filepath.Join(t.TempDir(), "memory")

	require.Error(t, copyCheckpointFile(source, destination))
	require.NoFileExists(t, destination, "an invalid snapshot must not publish a payload")
}

func TestCheckpointCopyRejectsDirectoryWithoutPartial(t *testing.T) {
	destination := filepath.Join(t.TempDir(), "state")
	require.Error(t, copyCheckpointFile(t.TempDir(), destination))
	require.NoFileExists(t, destination, "failed copy must not leave a partial payload")
}

func TestCheckpointCopyRejectsSymlinkSnapshot(t *testing.T) {
	dir := t.TempDir()
	source := filepath.Join(dir, "state")
	require.NoError(t, os.WriteFile(source, []byte("snapshot-state"), 0o600))
	link := filepath.Join(dir, "state-link")
	require.NoError(t, os.Symlink(source, link))
	destination := filepath.Join(t.TempDir(), "state")

	require.Error(t, copyCheckpointFile(link, destination))
	require.NoFileExists(t, destination)
}

func TestCheckpointCopyPublicationFailurePreservesDestination(t *testing.T) {
	source := filepath.Join(t.TempDir(), "state")
	require.NoError(t, os.WriteFile(source, []byte("snapshot-state"), 0o600))
	dir := t.TempDir()
	destination := filepath.Join(dir, "state")
	require.NoError(t, os.Mkdir(destination, 0o700))
	marker := filepath.Join(destination, "existing")
	require.NoError(t, os.WriteFile(marker, []byte("keep"), 0o600))

	require.Error(t, copyCheckpointFile(source, destination))
	contents, err := os.ReadFile(marker)
	require.NoError(t, err)
	require.Equal(t, "keep", string(contents))
	entries, err := os.ReadDir(dir)
	require.NoError(t, err)
	require.Len(t, entries, 1, "failed publication must remove only its temporary file")
}

func TestCheckpointCopyPublishesPrivateFile(t *testing.T) {
	source := filepath.Join(t.TempDir(), "memory")
	require.NoError(t, os.WriteFile(source, []byte("snapshot-memory"), 0o600))
	dir := t.TempDir()
	destination := filepath.Join(dir, "memory")
	require.NoError(t, os.WriteFile(destination, []byte("old"), 0o644))
	require.NoError(t, copyCheckpointFile(source, destination))
	info, err := os.Stat(destination)
	require.NoError(t, err)
	require.Equal(t, os.FileMode(0o600), info.Mode().Perm())
	entries, err := os.ReadDir(dir)
	require.NoError(t, err)
	require.Len(t, entries, 1)
}

// Exercise the Task payload archive and the CRI checkpoint/ directory boundary.
// This is not a substitute for running the deployed containerd CRI exporter.
func TestCheckpointPayloadSurvivesSourceJailRemoval(t *testing.T) {
	jail := t.TempDir()
	payload := t.TempDir()
	for name, contents := range map[string]string{"memory": "guest-memory", "state": "device-state"} {
		source := filepath.Join(jail, name)
		require.NoError(t, os.WriteFile(source, []byte(contents), 0o600))
		require.NoError(t, copyCheckpointFile(source, filepath.Join(payload, name)))
	}
	require.NoError(t, os.RemoveAll(jail))

	criCheckpoint := filepath.Join(t.TempDir(), "checkpoint")
	require.NoError(t, os.Mkdir(criCheckpoint, 0o700))
	reader := archive.Diff(context.Background(), "", payload)
	defer reader.Close()
	_, err := archive.Apply(context.Background(), criCheckpoint, reader)
	require.NoError(t, err)
	for name, contents := range map[string]string{"memory": "guest-memory", "state": "device-state"} {
		data, err := os.ReadFile(filepath.Join(criCheckpoint, name))
		require.NoError(t, err)
		require.Equal(t, contents, string(data))
	}
}
