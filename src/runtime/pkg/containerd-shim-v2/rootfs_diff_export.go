package containerdshim

import (
	"bytes"
	"encoding/xml"
	"fmt"
	"io"
	"math"
	"os"
	sysexec "os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"

	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/sirupsen/logrus"
	"golang.org/x/sys/unix"
)

const (
	thinSectorBytes  = int64(512)
	sparseCopyBytes  = int64(4 * 1024 * 1024)
	sparseBlockBytes = int64(4 * 1024)
)

type thinTable struct {
	poolMajor   uint32
	poolMinor   uint32
	devID       uint64
	deviceBytes int64
}

type thinPoolTable struct {
	metaMajor            uint32
	metaMinor            uint32
	dataBlockSizeSectors int64
}

type mappedExtent struct {
	offset int64
	length int64
}

func parseThinTable(table string) (thinTable, error) {
	fields := strings.Fields(table)
	if len(fields) != 5 || fields[0] != "0" || fields[2] != "thin" {
		return thinTable{}, fmt.Errorf("invalid thin table %q", table)
	}
	sectors, err := parsePositiveInt64(fields[1])
	if err != nil {
		return thinTable{}, fmt.Errorf("invalid thin length: %w", err)
	}
	major, minor, err := parseDevNumber(fields[3])
	if err != nil {
		return thinTable{}, fmt.Errorf("invalid thin pool device: %w", err)
	}
	devID, err := parseNonNegativeUint(fields[4])
	if err != nil {
		return thinTable{}, fmt.Errorf("invalid thin device id: %w", err)
	}
	deviceBytes, err := checkedMulInt64(sectors, thinSectorBytes)
	if err != nil {
		return thinTable{}, fmt.Errorf("thin device size overflow: %w", err)
	}
	return thinTable{poolMajor: major, poolMinor: minor, devID: devID, deviceBytes: deviceBytes}, nil
}

func parseThinPoolTable(table string) (thinPoolTable, error) {
	fields := strings.Fields(table)
	if len(fields) < 7 || fields[0] != "0" || fields[2] != "thin-pool" {
		return thinPoolTable{}, fmt.Errorf("invalid thin-pool table %q", table)
	}
	metaMajor, metaMinor, err := parseDevNumber(fields[3])
	if err != nil {
		return thinPoolTable{}, fmt.Errorf("invalid metadata device: %w", err)
	}
	if _, _, err := parseDevNumber(fields[4]); err != nil {
		return thinPoolTable{}, fmt.Errorf("invalid data device: %w", err)
	}
	blockSectors, err := parsePositiveInt64(fields[5])
	if err != nil {
		return thinPoolTable{}, fmt.Errorf("invalid data block size: %w", err)
	}
	return thinPoolTable{metaMajor: metaMajor, metaMinor: metaMinor, dataBlockSizeSectors: blockSectors}, nil
}

func parseDevNumber(value string) (uint32, uint32, error) {
	parts := strings.Split(value, ":")
	if len(parts) != 2 {
		return 0, 0, fmt.Errorf("expected major:minor, got %q", value)
	}
	major, err := strconv.ParseUint(parts[0], 10, 32)
	if err != nil {
		return 0, 0, err
	}
	minor, err := strconv.ParseUint(parts[1], 10, 32)
	if err != nil {
		return 0, 0, err
	}
	return uint32(major), uint32(minor), nil
}

func parsePositiveInt64(value string) (int64, error) {
	parsed, err := strconv.ParseUint(value, 10, 63)
	if err != nil || parsed == 0 {
		if err == nil {
			err = fmt.Errorf("must be positive")
		}
		return 0, err
	}
	return int64(parsed), nil
}

func parseNonNegativeUint(value string) (uint64, error) {
	return strconv.ParseUint(value, 10, 64)
}

func checkedMulInt64(left, right int64) (int64, error) {
	if left < 0 || right < 0 || (left != 0 && right > math.MaxInt64/left) {
		return 0, fmt.Errorf("integer overflow")
	}
	return left * right, nil
}

func checkedAddInt64(left, right int64) (int64, error) {
	if left < 0 || right < 0 || right > math.MaxInt64-left {
		return 0, fmt.Errorf("integer overflow")
	}
	return left + right, nil
}

func parseThinDumpXML(reader io.Reader, expectedDevID uint64, dataBlockSizeSectors int64, deviceBytes int64) ([]mappedExtent, error) {
	if dataBlockSizeSectors <= 0 || deviceBytes <= 0 {
		return nil, fmt.Errorf("invalid thin dump bounds")
	}
	blockBytes, err := checkedMulInt64(dataBlockSizeSectors, thinSectorBytes)
	if err != nil {
		return nil, err
	}

	decoder := xml.NewDecoder(reader)
	var (
		rootSeen   bool
		rootClosed bool
		targetSeen bool
		inTarget   bool
		extents    []mappedExtent
	)
	for {
		token, err := decoder.Token()
		if err == io.EOF {
			break
		}
		if err != nil {
			return nil, fmt.Errorf("decode thin dump XML: %w", err)
		}
		switch element := token.(type) {
		case xml.StartElement:
			if !rootSeen && element.Name.Local != "superblock" {
				return nil, fmt.Errorf("thin dump must start with superblock")
			}
			if rootClosed {
				return nil, fmt.Errorf("content after superblock")
			}
			switch element.Name.Local {
			case "superblock":
				if rootSeen || rootClosed {
					return nil, fmt.Errorf("invalid superblock nesting")
				}
				rootSeen = true
				value, present, err := xmlAttribute(element.Attr, "data_block_size")
				if err != nil {
					return nil, err
				}
				if present {
					rootDataBlocks, err := parseNonNegativeInt64(value)
					if err != nil {
						return nil, fmt.Errorf("invalid data_block_size: %w", err)
					}
					if rootDataBlocks != 0 && rootDataBlocks != dataBlockSizeSectors {
						return nil, fmt.Errorf("thin dump block size %d does not match table %d", rootDataBlocks, dataBlockSizeSectors)
					}
				}
			case "device":
				if !rootSeen || rootClosed {
					return nil, fmt.Errorf("device outside superblock")
				}
				value, present, err := xmlAttribute(element.Attr, "dev_id")
				if err != nil || !present {
					return nil, fmt.Errorf("device is missing dev_id")
				}
				devID, err := parseNonNegativeUint(value)
				if err != nil {
					return nil, fmt.Errorf("invalid device id: %w", err)
				}
				if devID == expectedDevID {
					if targetSeen {
						return nil, fmt.Errorf("duplicate target device %d", expectedDevID)
					}
					targetSeen = true
					inTarget = true
					if mapped, present, err := xmlAttribute(element.Attr, "mapped_blocks"); err != nil {
						return nil, err
					} else if present {
						if _, err := parseNonNegativeUint(mapped); err != nil {
							return nil, fmt.Errorf("invalid mapped_blocks: %w", err)
						}
					}
				}
			case "single_mapping":
				if inTarget {
					origin, err := mappingAttribute(element.Attr, "origin_block")
					if err != nil {
						return nil, err
					}
					if _, err := mappingAttribute(element.Attr, "data_block"); err != nil {
						return nil, err
					}
					extent, err := makeMappedExtent(origin, 1, blockBytes, deviceBytes)
					if err != nil {
						return nil, err
					}
					extents = append(extents, extent)
				}
			case "range_mapping":
				if inTarget {
					origin, err := mappingAttribute(element.Attr, "origin_begin")
					if err != nil {
						return nil, err
					}
					if _, err := mappingAttribute(element.Attr, "data_begin"); err != nil {
						return nil, err
					}
					length, err := mappingAttribute(element.Attr, "length")
					if err != nil {
						return nil, err
					}
					extent, err := makeMappedExtent(origin, length, blockBytes, deviceBytes)
					if err != nil {
						return nil, err
					}
					extents = append(extents, extent)
				}
			}
		case xml.EndElement:
			switch element.Name.Local {
			case "device":
				inTarget = false
			case "superblock":
				if !rootSeen || rootClosed {
					return nil, fmt.Errorf("invalid superblock end")
				}
				rootClosed = true
			}
		}
	}
	if !rootSeen || !rootClosed {
		return nil, fmt.Errorf("missing superblock")
	}
	if !targetSeen {
		return nil, fmt.Errorf("thin dump is missing device %d", expectedDevID)
	}
	sort.Slice(extents, func(i, j int) bool { return extents[i].offset < extents[j].offset })
	merged := make([]mappedExtent, 0, len(extents))
	for _, extent := range extents {
		if len(merged) == 0 {
			merged = append(merged, extent)
			continue
		}
		last := &merged[len(merged)-1]
		lastEnd := last.offset + last.length
		if extent.offset <= lastEnd {
			end := extent.offset + extent.length
			if end > lastEnd {
				last.length = end - last.offset
			}
			continue
		}
		merged = append(merged, extent)
	}
	return merged, nil
}

func xmlAttribute(attrs []xml.Attr, name string) (string, bool, error) {
	for _, attr := range attrs {
		if attr.Name.Local == name {
			return attr.Value, true, nil
		}
	}
	return "", false, nil
}

func parseNonNegativeInt64(value string) (int64, error) {
	parsed, err := strconv.ParseUint(value, 10, 63)
	if err != nil {
		return 0, err
	}
	return int64(parsed), nil
}

func mappingAttribute(attrs []xml.Attr, name string) (int64, error) {
	value, present, err := xmlAttribute(attrs, name)
	if err != nil || !present {
		return 0, fmt.Errorf("mapping is missing %s", name)
	}
	return parseNonNegativeInt64(value)
}

func makeMappedExtent(origin, blocks, blockBytes, deviceBytes int64) (mappedExtent, error) {
	if blocks <= 0 {
		return mappedExtent{}, fmt.Errorf("mapping length must be positive")
	}
	offset, err := checkedMulInt64(origin, blockBytes)
	if err != nil {
		return mappedExtent{}, err
	}
	length, err := checkedMulInt64(blocks, blockBytes)
	if err != nil {
		return mappedExtent{}, err
	}
	end, err := checkedAddInt64(offset, length)
	if err != nil || end > deviceBytes {
		return mappedExtent{}, fmt.Errorf("mapping exceeds thin device")
	}
	return mappedExtent{offset: offset, length: length}, nil
}

func copyMappedExtents(src, dst *os.File, extents []mappedExtent, deviceBytes int64) (int64, error) {
	if deviceBytes < 0 {
		return 0, fmt.Errorf("invalid device size")
	}
	if err := dst.Truncate(deviceBytes); err != nil {
		return 0, err
	}
	buffer := make([]byte, sparseCopyBytes)
	var copied int64
	for _, extent := range extents {
		if extent.offset < 0 || extent.length <= 0 {
			return 0, fmt.Errorf("invalid mapped extent")
		}
		end, err := checkedAddInt64(extent.offset, extent.length)
		if err != nil || end > deviceBytes {
			return 0, fmt.Errorf("mapped extent exceeds device")
		}
		for offset := extent.offset; offset < end; {
			want := int64(len(buffer))
			if remaining := end - offset; remaining < want {
				want = remaining
			}
			n, readErr := src.ReadAt(buffer[:want], offset)
			if readErr != nil && readErr != io.EOF {
				return 0, readErr
			}
			if n != int(want) {
				return 0, io.ErrUnexpectedEOF
			}
			for blockStart := 0; blockStart < n; {
				blockEnd := blockStart + int(sparseBlockBytes)
				if blockEnd > n {
					blockEnd = n
				}
				nonZero := false
				for _, value := range buffer[blockStart:blockEnd] {
					if value != 0 {
						nonZero = true
						break
					}
				}
				if !nonZero {
					blockStart = blockEnd
					continue
				}
				writeStart := blockStart
				blockStart = blockEnd
				for blockStart < n {
					nextEnd := blockStart + int(sparseBlockBytes)
					if nextEnd > n {
						nextEnd = n
					}
					blockNonZero := false
					for _, value := range buffer[blockStart:nextEnd] {
						if value != 0 {
							blockNonZero = true
							break
						}
					}
					if !blockNonZero {
						break
					}
					blockStart = nextEnd
				}
				written := blockStart - writeStart
				n, err := dst.WriteAt(buffer[writeStart:blockStart], offset+int64(writeStart))
				if err != nil {
					return 0, err
				}
				if n != written {
					return 0, io.ErrShortWrite
				}
				copied += int64(written)
			}
			offset += int64(n)
		}
	}
	return copied, nil
}

func exportThinRootfsDiff(d vc.ContainerBlockDrive, stat os.FileInfo, dst string) (int, int64, int64, error) {
	if stat.Mode()&os.ModeDevice == 0 || stat.Mode()&os.ModeCharDevice != 0 {
		return 0, 0, 0, fmt.Errorf("source is not a block device")
	}
	source, err := os.Open(d.DriveFile)
	if err != nil {
		return 0, 0, 0, err
	}
	defer source.Close()
	if err := source.Sync(); err != nil {
		return 0, 0, 0, fmt.Errorf("sync thin source: %w", err)
	}
	sourceStat, ok := stat.Sys().(*syscall.Stat_t)
	if !ok {
		return 0, 0, 0, fmt.Errorf("missing Linux device metadata")
	}
	sourceMajor := unix.Major(uint64(sourceStat.Rdev))
	sourceMinor := unix.Minor(uint64(sourceStat.Rdev))
	sourceDMName, err := readDMName(sourceMajor, sourceMinor)
	if err != nil {
		return 0, 0, 0, err
	}

	thinOutput, err := runDMSetup("table", sourceDMName)
	if err != nil {
		return 0, 0, 0, fmt.Errorf("dmsetup thin table: %w", err)
	}
	thin, err := parseThinTable(thinOutput)
	if err != nil {
		return 0, 0, 0, err
	}
	if uint32(sourceMajor) == 0 && uint32(sourceMinor) == 0 {
		return 0, 0, 0, fmt.Errorf("invalid source device number")
	}
	poolName, err := readDMName(thin.poolMajor, thin.poolMinor)
	if err != nil {
		return 0, 0, 0, err
	}
	poolTable, err := runDMSetup("table", poolName)
	if err != nil {
		return 0, 0, 0, fmt.Errorf("dmsetup thin-pool table: %w", err)
	}
	pool, err := parseThinPoolTable(poolTable)
	if err != nil {
		return 0, 0, 0, err
	}
	metaName, err := readDMName(pool.metaMajor, pool.metaMinor)
	if err != nil {
		return 0, 0, 0, err
	}
	metaPath := filepath.Join("/dev/mapper", metaName)
	lock, err := openThinPoolLock(poolName)
	if err != nil {
		return 0, 0, 0, err
	}
	defer lock.Close()
	lockFD := int(lock.Fd())
	if err := syscall.Flock(lockFD, syscall.LOCK_EX); err != nil {
		return 0, 0, 0, err
	}
	dump, err := func() ([]byte, error) {
		if _, err := runDMSetup("message", poolName, "0", "reserve_metadata_snap"); err != nil {
			return nil, fmt.Errorf("reserve metadata snapshot: %w", err)
		}
		defer func() {
			if _, releaseErr := runDMSetup("message", poolName, "0", "release_metadata_snap"); releaseErr != nil {
				shimLog.WithError(releaseErr).WithField("pool", poolName).Warn("release thin metadata snapshot failed")
			}
		}()
		output, err := runCommand("thin_dump", "--metadata-snap", "--dev-id", strconv.FormatUint(thin.devID, 10), metaPath)
		if err != nil {
			return nil, fmt.Errorf("thin_dump: %w", err)
		}
		return output, nil
	}()
	unlockErr := syscall.Flock(lockFD, syscall.LOCK_UN)
	if err != nil {
		return 0, 0, 0, err
	}
	if unlockErr != nil {
		return 0, 0, 0, fmt.Errorf("unlock thin pool metadata snapshot: %w", unlockErr)
	}
	extents, err := parseThinDumpXML(bytes.NewReader(dump), thin.devID, pool.dataBlockSizeSectors, thin.deviceBytes)
	if err != nil {
		return 0, 0, 0, err
	}
	destination, err := os.OpenFile(dst, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0600)
	if err != nil {
		return 0, 0, 0, err
	}
	closed := false
	defer func() {
		if !closed {
			_ = destination.Close()
		}
	}()
	if err := destination.Chmod(0600); err != nil {
		return 0, 0, 0, err
	}
	copied, err := copyMappedExtents(source, destination, extents, thin.deviceBytes)
	if err != nil {
		return 0, 0, 0, err
	}
	if err := destination.Close(); err != nil {
		closed = true
		return 0, 0, 0, err
	}
	closed = true
	return len(extents), copied, thin.deviceBytes, nil
}

func runDMSetup(args ...string) (string, error) {
	output, err := runCommand("dmsetup", args...)
	return string(output), err
}

func runCommand(name string, args ...string) ([]byte, error) {
	cmd := sysexec.Command(name, args...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	output, err := cmd.Output()
	if err != nil {
		detail := strings.TrimSpace(stderr.String())
		if detail == "" {
			return output, fmt.Errorf("%s %s: %w", name, strings.Join(args, " "), err)
		}
		return output, fmt.Errorf("%s %s: %w: %s", name, strings.Join(args, " "), err, detail)
	}
	return output, nil
}

func readDMName(major, minor uint32) (string, error) {
	value, err := os.ReadFile(fmt.Sprintf("/sys/dev/block/%d:%d/dm/name", major, minor))
	if err != nil {
		return "", err
	}
	name := strings.TrimSpace(string(value))
	if name == "" || strings.ContainsAny(name, "/\\") || name == "." || name == ".." || strings.Contains(name, "..") {
		return "", fmt.Errorf("unsafe device mapper name %q", name)
	}
	return name, nil
}

func openThinPoolLock(poolName string) (*os.File, error) {
	safe := strings.Map(func(r rune) rune {
		if r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9' || r == '_' || r == '-' {
			return r
		}
		return '_'
	}, poolName)
	if safe == "" {
		safe = "pool"
	}
	name := "thin-meta-" + safe + ".lock"
	preferred := filepath.Join("/run/vc", name)
	if lock, err := os.OpenFile(preferred, os.O_CREATE|os.O_RDWR, 0600); err == nil {
		return lock, nil
	}
	return os.OpenFile(filepath.Join(os.TempDir(), name), os.O_CREATE|os.O_RDWR, 0600)
}

func rootfsDiffDrive(d vc.ContainerBlockDrive, name string, size int64) checkpointBlockDrive {
	return checkpointBlockDrive{
		ContainerID: d.ContainerID, GuestID: d.GuestID, BlockDriveID: d.BlockDriveID, Slot: d.Slot,
		File: name, Format: "raw", Size: size,
	}
}

func exportRootfsDiffWithThin(d vc.ContainerBlockDrive, stat os.FileInfo, dst, name string) (rootfsDiffExport, bool) {
	started := time.Now()
	mapped, copied, deviceBytes, err := exportThinRootfsDiff(d, stat, dst)
	if err == nil {
		shimLog.WithFields(logrus.Fields{
			"container": d.ContainerID, "block_drive": d.BlockDriveID, "drive_file": d.DriveFile,
			"export": dst, "export_method": "thin_dump", "mapped_extents": mapped,
			"copied_bytes": copied, "device_bytes": deviceBytes, "elapsed_ms": time.Since(started).Milliseconds(),
		}).Info("checkpoint rootfs diff exported")
		return rootfsDiffExport{drive: rootfsDiffDrive(d, name, stat.Size())}, true
	}
	os.Remove(dst)
	shimLog.WithFields(logrus.Fields{"container": d.ContainerID, "block_drive": d.BlockDriveID, "drive_file": d.DriveFile}).WithError(err).Warn("thin rootfs diff export unavailable; falling back to dd")
	return rootfsDiffExport{}, false
}
