// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0

//go:build linux

package sparsediff

import (
	"os"
	"path/filepath"
	"strings"

	"github.com/moby/sys/mountinfo"
	"golang.org/x/sys/unix"
)

// StageOrCopy stages sourcePath onto destinationPath, preferring an O(1)
// copy-on-write clone over a data copy.
//
// The restore staging target (the Firecracker jail drive) frequently lives
// behind a bind mount: /run/vc/firecracker is a bind of /data/vc-firecracker.
// firecracker's jailed drive path (/run/vc/firecracker/<id>/root/drive_N) and
// its host sibling (/data/vc-firecracker/<id>/root/drive_N) are the SAME inode,
// but FICLONE across two distinct mount points of the same filesystem fails
// with EXDEV ("invalid cross-device link"). The kernel requires both ends of the
// clone to be reachable within one mount.
//
// To stay on one mount, resolve destinationPath to its sibling path under the
// filesystem's top-level mount (e.g. /data) and clone there; the jail sees the
// clone because it is the same inode. If the clone cannot be placed on a
// single mount (or FICLONE is unsupported), fall back to the hole-preserving
// CopySparse so correctness never depends on clone support.
//
// It returns the number of bytes copied by the fallback (0 for a clone), and
// whether a clone was used.
func StageOrCopy(sourcePath, destinationPath string) (copiedBytes int64, cloned bool, err error) {
	if sib, ok := siblingSameMountPath(destinationPath); ok {
		if cloneErr := cloneFile(sourcePath, sib); cloneErr == nil {
			return 0, true, nil
		}
	}
	n, _, copyErr := CopySparse(sourcePath, destinationPath)
	return n, false, copyErr
}

// cloneFile performs a whole-file FICLONE from src to dst (dst is truncated to
// src's size by the ioctl). It leaves dst absent on failure.
func cloneFile(src, dst string) error {
	sf, err := os.Open(src)
	if err != nil {
		return err
	}
	defer sf.Close()
	df, err := os.OpenFile(dst, os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0600)
	if err != nil {
		return err
	}
	cerr := unix.IoctlFileClone(int(df.Fd()), int(sf.Fd()))
	closeErr := df.Close()
	if cerr != nil {
		_ = os.Remove(dst)
		return cerr
	}
	return closeErr
}

// siblingSameMountPath returns a path to the same inode as path, but reached
// through the filesystem's top-level (non-bind) mount point, so that FICLONE
// clones onto a single mount. It returns false when path is not under a bind
// mount (the original path is already on a single mount) or resolution fails.
//
// Mapping: for the bind mount with Mountpoint M and Root R, and the filesystem's
// top-level mount at P (Root "/"), a file F under M maps to P + R + (F - M).
func siblingSameMountPath(path string) (string, bool) {
	abs, err := filepath.Abs(path)
	if err != nil {
		return "", false
	}
	mounts, err := mountinfo.GetMounts(nil)
	if err != nil {
		return "", false
	}
	// Find the mount that contains the path (longest matching mountpoint).
	var owner *mountinfo.Info
	for _, m := range mounts {
		if abs == m.Mountpoint || strings.HasPrefix(abs, m.Mountpoint+"/") {
			if owner == nil || len(m.Mountpoint) > len(owner.Mountpoint) {
				owner = m
			}
		}
	}
	if owner == nil || owner.Root == "/" {
		// Not behind a bind (or already at fs root): path is single-mount.
		return "", false
	}
	// Find the top-level mount of the same filesystem (same dev, fs root "/").
	var top *mountinfo.Info
	for _, m := range mounts {
		if m.Major == owner.Major && m.Minor == owner.Minor && m.Root == "/" {
			if top == nil || len(m.Mountpoint) < len(top.Mountpoint) {
				top = m
			}
		}
	}
	if top == nil {
		return "", false
	}
	rel := strings.TrimPrefix(abs, owner.Mountpoint)
	sibling := filepath.Join(top.Mountpoint, strings.TrimPrefix(owner.Root, "/"), rel)
	if sibling == abs {
		return "", false
	}
	return sibling, true
}
