// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0

package sparsediff

import (
	"crypto/sha256"
	"encoding/hex"
	"io"
	"os"
	"syscall"
	"testing"
)

// buildSparse creates a file of the given apparent size with data only in the
// requested ranges, so tests can prove the copy stayed sparse instead of
// materializing every block.
func buildSparse(t *testing.T, path string, size int64, ranges ...[2]int64) {
	t.Helper()
	f, err := os.OpenFile(path, os.O_CREATE|os.O_RDWR|os.O_TRUNC, 0600)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	if err := f.Truncate(size); err != nil {
		t.Fatal(err)
	}
	pattern := []byte("0123456789abcdef")
	for i, r := range ranges {
		buf := make([]byte, r[1]-r[0])
		for j := range buf {
			buf[j] = pattern[(i+j)%len(pattern)]
		}
		if _, err := f.WriteAt(buf, r[0]); err != nil {
			t.Fatal(err)
		}
	}
}

func blocksAllocated(t *testing.T, path string) int64 {
	t.Helper()
	info, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	sys, ok := info.Sys().(*syscall.Stat_t)
	if !ok {
		return -1
	}
	return sys.Blocks
}

func digestOf(t *testing.T, path string) string {
	t.Helper()
	f, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		t.Fatal(err)
	}
	return hex.EncodeToString(h.Sum(nil))
}

func TestCopySparsePreservesContent(t *testing.T) {
	dir := t.TempDir()
	src := dir + "/src.img"
	dst := dir + "/dst.img"
	const size = int64(64 << 20)
	buildSparse(t, src, size, [2]int64{0, 4096}, [2]int64{1 << 20, (1 << 20) + 8192}, [2]int64{size - 4096, size})

	copied, sparse, err := CopySparse(src, dst)
	if err != nil {
		t.Fatalf("CopySparse: %v", err)
	}
	if !sparse {
		t.Fatal("expected the sparse path to be used for a regular sparse file")
	}
	if copied <= 0 {
		t.Fatalf("expected positive copied bytes, got %d", copied)
	}
	if info, _ := os.Stat(dst); info.Size() != size {
		t.Fatalf("destination apparent size = %d, want %d", info.Size(), size)
	}
	if a, b := digestOf(t, src), digestOf(t, dst); a != b {
		t.Fatalf("content digest mismatch: src=%s dst=%s", a, b)
	}
}

func TestCopySparseStaysSparse(t *testing.T) {
	dir := t.TempDir()
	src := dir + "/src.img"
	dst := dir + "/dst.img"
	const size = int64(256 << 20)
	buildSparse(t, src, size, [2]int64{4 << 20, (4 << 20) + 64<<10})

	if _, sparse, err := CopySparse(src, dst); err != nil || !sparse {
		t.Fatalf("CopySparse sparse=%v err=%v", sparse, err)
	}
	blocks := blocksAllocated(t, dst)
	if blocks < 0 {
		t.Skip("stat blocks unavailable on this platform")
	}
	// A fully materialized 256 MiB file is size/512 blocks; the sparse copy
	// must allocate far less (limit = 1/8 of the fully dense count).
	if limit := size / 512 / 8; blocks > limit {
		t.Fatalf("destination not sparse: allocated %d blocks (limit %d, dense would be %d)", blocks, limit, size/512)
	}
}

func TestCopySparseEmptyFile(t *testing.T) {
	dir := t.TempDir()
	src := dir + "/src.img"
	dst := dir + "/dst.img"
	if err := os.WriteFile(src, nil, 0600); err != nil {
		t.Fatal(err)
	}
	copied, _, err := CopySparse(src, dst)
	if err != nil {
		t.Fatalf("CopySparse: %v", err)
	}
	if copied != 0 {
		t.Fatalf("expected 0 copied bytes for empty file, got %d", copied)
	}
	if info, _ := os.Stat(dst); info.Size() != 0 {
		t.Fatalf("expected empty destination, got %d bytes", info.Size())
	}
}

func TestCopySparseAllHoles(t *testing.T) {
	dir := t.TempDir()
	src := dir + "/src.img"
	dst := dir + "/dst.img"
	const size = int64(32 << 20)
	buildSparse(t, src, size)

	copied, sparse, err := CopySparse(src, dst)
	if err != nil {
		t.Fatalf("CopySparse: %v", err)
	}
	if !sparse {
		t.Fatal("expected sparse path for an all-hole regular file")
	}
	if copied != 0 {
		t.Fatalf("expected 0 copied bytes for an all-hole file, got %d", copied)
	}
	if info, _ := os.Stat(dst); info.Size() != size {
		t.Fatalf("destination apparent size = %d, want %d", info.Size(), size)
	}
}
