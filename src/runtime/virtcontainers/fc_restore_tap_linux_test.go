//go:build linux

package virtcontainers

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"os"
	"testing"

	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"
)

// Exercise Kata's TAP creation and the kernel's attach semantics, using
// Firecracker's TUNSETIFF flags at the HTTP boundary but no actual VMM.
func TestRestoreVMLoadReopensPersistentTargetTAP(t *testing.T) {
	if os.Getuid() != 0 {
		t.Skip("TAP creation requires CAP_NET_ADMIN")
	}
	// The fixture only needs rtnetlink, not XFRM or netfilter sockets.
	handle, err := netlink.NewHandle(unix.NETLINK_ROUTE)
	if err != nil {
		t.Fatal(err)
	}
	defer handle.Close()
	tapName := fmt.Sprintf("katar%08x", os.Getpid())
	tap, fds, err := createLink(handle, tapName, &netlink.Tuntap{}, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer handle.LinkDel(tap)
	for _, fd := range fds {
		defer fd.Close()
	}
	if len(fds) != 1 {
		t.Fatalf("Kata created %d queue FDs, want one", len(fds))
	}
	wantIndex := tap.Attrs().Index

	attach := func() error {
		fd, err := unix.Open("/dev/net/tun", unix.O_RDWR|unix.O_CLOEXEC, 0)
		if err != nil {
			return err
		}
		defer unix.Close(fd)
		ifr, err := unix.NewIfreq(tapName)
		if err != nil {
			return err
		}
		ifr.SetUint16(unix.IFF_TAP | unix.IFF_NO_PI | unix.IFF_VNET_HDR)
		return unix.IoctlIfreq(fd, unix.TUNSETIFF, ifr)
	}
	if err := attach(); !errors.Is(err, unix.EBUSY) {
		t.Fatalf("attaching a second FD before restore: %v, want EBUSY", err)
	}
	fc := w7RestoreFC(t)
	w7QueueRestoreDevices(t, fc, firecrackerDevice{dev: w7RestoreVeth("eth0", tapName, fds...), devType: NetDev})
	result := make(chan error, 1)
	w7RestoreServer(t, fc, func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPut || r.URL.Path != "/snapshot/load" {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		// Prove it still exists before TUNSETIFF, which could otherwise
		// create a replacement and hide the loss of the original interface.
		existing, err := handle.LinkByName(tapName)
		if err == nil {
			if got := existing.Attrs().Index; got != wantIndex {
				err = fmt.Errorf("TAP ifindex = %d, want original %d", got, wantIndex)
			} else {
				err = attach()
			}
		}
		result <- err
		w.WriteHeader(http.StatusNoContent)
	})
	if err := fc.RestoreVM(context.Background(), true); err != nil {
		t.Fatalf("restore VM: %v", err)
	}
	if err := <-result; err != nil {
		t.Fatalf("attach to the original TAP at snapshot load: %v", err)
	}
	t.Logf("occupied TAP returned EBUSY; reopened original TAP at load with ifindex %d", wantIndex)
}
