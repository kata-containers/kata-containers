// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0

package sparsediff

import (
	"errors"
	"io"
	"os"

	"golang.org/x/sys/unix"
)

// seekData returns the offset of the next data region at or after start.
// ENXIO means "no more data from here"; EINVAL/ENOTSUP mean the backing store
// does not implement SEEK_DATA and the caller must fall back to a dense copy.
func seekData(f *os.File, start int64) (int64, error) {
	off, err := unix.Seek(int(f.Fd()), start, unix.SEEK_DATA)
	if err != nil {
		if errors.Is(err, unix.ENXIO) {
			info, statErr := f.Stat()
			if statErr != nil {
				return 0, statErr
			}
			return info.Size(), nil
		}
		if seekUnsupported(err) {
			return 0, errSeekDataUnsupported
		}
		return 0, err
	}
	return off, nil
}

// seekHole returns the offset of the hole that follows the data region at start.
func seekHole(f *os.File, start int64) (int64, error) {
	off, err := unix.Seek(int(f.Fd()), start, unix.SEEK_HOLE)
	if err != nil {
		if seekUnsupported(err) {
			return 0, errSeekDataUnsupported
		}
		return 0, err
	}
	return off, nil
}

func seekUnsupported(err error) bool {
	return errors.Is(err, unix.EINVAL) || errors.Is(err, unix.ENOTSUP) || errors.Is(err, unix.EOPNOTSUPP)
}

// copyRange copies the [start, holeStart) range from source to destination,
// clamped to the file size. It prefers copy_file_range (kernel-side copy) and
// falls back to bounded ReadAt/WriteAt buffers when the filesystem pair does
// not support it. It returns the bytes written.
func copyRange(source, destination *os.File, start, holeStart, size int64) int64 {
	length := holeStart - start
	if start+length > size {
		length = size - start
	}
	if length <= 0 {
		return 0
	}
	var written int64
	for written < length {
		chunk := length - written
		if chunk > 1<<30 {
			chunk = 1 << 30
		}
		inOff := start + written
		outOff := start + written
		n, err := unix.CopyFileRange(int(source.Fd()), &inOff, int(destination.Fd()), &outOff, int(chunk), 0)
		if err == nil && n > 0 {
			written += int64(n)
			continue
		}
		if err != nil && !errors.Is(err, unix.EXDEV) && !errors.Is(err, unix.EINVAL) && !errors.Is(err, unix.ENOSYS) && !errors.Is(err, unix.EOPNOTSUPP) {
			return written
		}
		// Fallback for the remainder of the range.
		buf := make([]byte, 1<<20)
		for written < length {
			step := int64(len(buf))
			if remaining := length - written; remaining < step {
				step = remaining
			}
			m, readErr := source.ReadAt(buf[:step], start+written)
			if m > 0 {
				if _, writeErr := destination.WriteAt(buf[:m], start+written); writeErr != nil {
					return written
				}
				written += int64(m)
			}
			if readErr != nil {
				if errors.Is(readErr, io.EOF) {
					break
				}
				return written
			}
		}
		break
	}
	return written
}
