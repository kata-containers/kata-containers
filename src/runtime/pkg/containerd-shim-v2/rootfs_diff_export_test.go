package containerdshim

import (
	"bytes"
	"os"
	"path/filepath"
	"syscall"
	"testing"

	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
)

func TestParseThinTable(t *testing.T) {
	got, err := parseThinTable("0 20971520 thin 253:5 10")
	if err != nil {
		t.Fatal(err)
	}
	if got.deviceBytes != 20971520*512 || got.poolMajor != 253 || got.poolMinor != 5 || got.devID != 10 {
		t.Fatalf("unexpected thin table: %+v", got)
	}
	for _, input := range []string{"1 10 thin 253:5 10", "0 10 linear 253:5 10", "0 bad thin 253:5 10", "0 10 thin 253 10"} {
		if _, err := parseThinTable(input); err == nil {
			t.Fatalf("expected error for %q", input)
		}
	}
}

func TestParseThinPoolTable(t *testing.T) {
	got, err := parseThinPoolTable("0 570425344 thin-pool 253:3 253:4 128 0 0")
	if err != nil {
		t.Fatal(err)
	}
	if got.metaMajor != 253 || got.metaMinor != 3 || got.dataBlockSizeSectors != 128 {
		t.Fatalf("unexpected pool table: %+v", got)
	}
	for _, input := range []string{"1 10 thin-pool 253:3 253:4 128 0 0", "0 10 thin 253:3 253:4 128", "0 10 thin-pool bad 253:4 128"} {
		if _, err := parseThinPoolTable(input); err == nil {
			t.Fatalf("expected error for %q", input)
		}
	}
}

func TestParseThinDumpXML(t *testing.T) {
	xml := `<superblock data_block_size="128"><device dev_id="10" mapped_blocks="104"><single_mapping origin_block="0" data_block="43039" time="27"/><range_mapping origin_begin="1" data_begin="6748" length="65" time="0"/></device></superblock>`
	got, err := parseThinDumpXML(bytes.NewBufferString(xml), 10, 128, 128*512*100)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != 1 || got[0].offset != 0 || got[0].length != 66*128*512 {
		t.Fatalf("unexpected extents: %+v", got)
	}

	empty := `<superblock data_block_size="128"><device dev_id="10" mapped_blocks="0"/></superblock>`
	got, err = parseThinDumpXML(bytes.NewBufferString(empty), 10, 128, 128*512)
	if err != nil || len(got) != 0 {
		t.Fatalf("empty device: extents=%v err=%v", got, err)
	}

	cases := []string{
		`<superblock data_block_size="64"><device dev_id="10"/></superblock>`,
		`<superblock><device dev_id="11"/></superblock>`,
		`<superblock data_block_size="128"><device dev_id="10"><range_mapping origin_begin="2" data_begin="0" length="2"/></device></superblock>`,
	}
	for _, input := range cases {
		if _, err := parseThinDumpXML(bytes.NewBufferString(input), 10, 128, 128*512); err == nil {
			t.Fatalf("expected XML error for %s", input)
		}
	}
}

func TestCopyMappedExtents(t *testing.T) {
	dir := t.TempDir()
	srcPath := filepath.Join(dir, "src")
	dstPath := filepath.Join(dir, "dst")
	full := bytes.Repeat([]byte{0}, 128*512*12)
	copy(full[128*512*2:128*512*3], bytes.Repeat([]byte{0x41}, 128*512))
	copy(full[128*512*5:128*512*7], bytes.Repeat([]byte{0x42}, 2*128*512))
	if err := os.WriteFile(srcPath, full, 0600); err != nil {
		t.Fatal(err)
	}
	src, err := os.Open(srcPath)
	if err != nil {
		t.Fatal(err)
	}
	defer src.Close()
	dst, err := os.OpenFile(dstPath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0600)
	if err != nil {
		t.Fatal(err)
	}
	defer dst.Close()
	extents := []mappedExtent{{offset: 0, length: int64(len(full))}}
	if _, err := copyMappedExtents(src, dst, extents, int64(len(full))); err != nil {
		t.Fatal(err)
	}
	got, err := os.ReadFile(dstPath)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(got, full) {
		t.Fatal("copied bytes differ")
	}
	info, err := dst.Stat()
	if err != nil {
		t.Fatal(err)
	}
	if info.Size() != int64(len(full)) {
		t.Fatalf("size=%d", info.Size())
	}
	stat, ok := info.Sys().(*syscall.Stat_t)
	if !ok {
		t.Fatal("missing Linux destination stat")
	}
	if stat.Blocks >= int64(len(full))/512 {
		t.Fatalf("destination was not sparse: %d blocks", stat.Blocks)
	}
}

func TestExportRootfsDiffFallsBackToDD(t *testing.T) {
	dir := t.TempDir()
	source := filepath.Join(dir, "source")
	data := bytes.Repeat([]byte{0x5a}, 8192)
	if err := os.WriteFile(source, data, 0600); err != nil {
		t.Fatal(err)
	}
	result := exportRootfsDiff(dir, vc.ContainerBlockDrive{DriveFile: source, BlockDriveID: "test"})
	if result.err != nil {
		t.Fatal(result.err)
	}
	got, err := os.ReadFile(filepath.Join(dir, "rootfs-diff.test"))
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(got, data) {
		t.Fatal("dd fallback output differs")
	}
}
