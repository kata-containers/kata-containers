// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0

// Package sparsediff copies files while preserving their hole structure.
//
// It exists for the Kata Firecracker restore staging path. A checkpoint's
// exported writable rootfs (rootfs-diff.<drive>) is a sparse regular file whose
// apparent size is the full multi-GB drive but whose allocated extents are tens
// of MB. `dd conv=sparse` reads every block to discover holes, so staging cost
// scales with the nominal device size. SEEK_DATA lets the kernel report exactly
// which ranges hold data, so the copy scales with written data instead.
package sparsediff

import (
	"errors"
	"fmt"
	"io"
	"os"
)

var (
	// errSeekDataUnsupported means the file's backing store does not implement
	// SEEK_DATA/SEEK_HOLE (e.g. block devices, some network filesystems). The
	// caller must fall back to a dense copy.
	errSeekDataUnsupported = errors.New("SEEK_DATA unsupported")
)

// CopySparse copies sourcePath to destinationPath, copying only the data
// extents reported by SEEK_DATA and leaving holes where the source is sparse.
// The destination is sized to the source's apparent size so a later reader
// still sees the full nominal file.
//
// If the source is not a sparse-capable regular file (block device, filesystem
// without SEEK_DATA), CopySparse falls back to a dense io.Copy so correctness
// never depends on hole discovery. It reports whether the sparse path was used.
func CopySparse(sourcePath, destinationPath string) (copiedBytes int64, sparse bool, err error) {
	source, err := os.Open(sourcePath)
	if err != nil {
		return 0, false, fmt.Errorf("open sparse source %s: %w", sourcePath, err)
	}
	defer source.Close()

	info, err := source.Stat()
	if err != nil {
		return 0, false, fmt.Errorf("stat sparse source %s: %w", sourcePath, err)
	}
	if !info.Mode().IsRegular() {
		// Block devices and other non-regular files cannot be hole-probed;
		// fall back to a dense copy is the caller's decision, so signal by
		// returning errSeekDataUnsupported-style semantics via sparse=false.
		return denseCopy(source, destinationPath, info.Size(), "non-regular source")
	}
	size := info.Size()

	destination, err := openTruncated(destinationPath)
	if err != nil {
		return 0, false, err
	}
	defer destination.Close()
	if size == 0 {
		return 0, true, nil
	}
	if err := destination.Truncate(size); err != nil {
		return 0, false, fmt.Errorf("size sparse destination %s: %w", destinationPath, err)
	}

	copied, err := copyExtents(source, destination, size)
	if err == nil {
		return copied, true, nil
	}
	if !errors.Is(err, errSeekDataUnsupported) {
		return 0, false, err
	}
	// Restart from a clean destination and copy densely.
	if truncErr := destination.Truncate(0); truncErr != nil {
		return 0, false, fmt.Errorf("reset sparse destination %s: %w", destinationPath, truncErr)
	}
	if _, seekErr := source.Seek(0, io.SeekStart); seekErr != nil {
		return 0, false, fmt.Errorf("rewind sparse source %s: %w", sourcePath, seekErr)
	}
	n, copyErr := io.Copy(destination, source)
	if copyErr != nil {
		return n, false, fmt.Errorf("copy sparse source %s: %w", sourcePath, copyErr)
	}
	if n != size {
		return n, false, fmt.Errorf("copy sparse source %s: copied %d of %d bytes", sourcePath, n, size)
	}
	return n, false, nil
}

func denseCopy(source *os.File, destinationPath string, size int64, reason string) (int64, bool, error) {
	destination, err := openTruncated(destinationPath)
	if err != nil {
		return 0, false, err
	}
	defer destination.Close()
	n, err := io.Copy(destination, source)
	if err != nil {
		return n, false, fmt.Errorf("dense copy (%s) to %s: %w", reason, destinationPath, err)
	}
	if n != size {
		return n, false, fmt.Errorf("dense copy (%s) to %s: copied %d of %d bytes", reason, destinationPath, n, size)
	}
	return n, false, nil
}

func openTruncated(path string) (*os.File, error) {
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0600)
	if err != nil {
		return nil, fmt.Errorf("create destination %s: %w", path, err)
	}
	return f, nil
}

// copyExtents walks the source's data extents and copies only those ranges.
func copyExtents(source, destination *os.File, size int64) (int64, error) {
	var copied int64
	offset := int64(0)
	for offset < size {
		dataStart, err := seekData(source, offset)
		if err != nil {
			return copied, err
		}
		if dataStart >= size {
			break
		}
		holeStart, err := seekHole(source, dataStart)
		if err != nil {
			return copied, err
		}
		copied += copyRange(source, destination, dataStart, holeStart, size)
		offset = holeStart
	}
	return copied, nil
}
