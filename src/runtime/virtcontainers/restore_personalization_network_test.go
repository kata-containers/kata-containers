// SPDX-License-Identifier: Apache-2.0

//go:build linux

package virtcontainers

import (
	"context"
	"net"
	"testing"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/stretchr/testify/require"
	"github.com/vishvananda/netlink"
)

// personalizationNetworkAgent captures every personalization exec so the
// network-identity rewrite commands can be asserted against the sandbox's
// actual endpoints.
type personalizationNetworkAgent struct {
	*mockAgent
	commands [][]string
}

func (a *personalizationNetworkAgent) exec(_ context.Context, _ *Sandbox, _ Container, cmd types.Cmd) (*Process, error) {
	a.commands = append(a.commands, cmd.Args)
	return &Process{Token: "net-personalize"}, nil
}

func (a *personalizationNetworkAgent) waitProcess(context.Context, *Container, string) (int32, error) {
	return 0, nil
}

// TestPersonalizeRestoredSandboxRewritesNetworkIdentity pins the guest-side
// network identity rewrite: every sandbox endpoint must produce one exec
// that retargets the in-guest link to THIS instance's endpoint identity
// (name, MAC, addresses). A restored VM carries the source's kernel netdev
// state in its memory image; without the rewrite, every instance restored
// from one template announces the source's IP/MAC on the network (gate-5
// evidence: two concurrent restores + source all announced 10.250.0.5 /
// fa:b0:00:a6:1e:46).
func TestPersonalizeRestoredSandboxRewritesNetworkIdentity(t *testing.T) {
	_, parsed, err := net.ParseCIDR("10.250.0.142/16")
	require.NoError(t, err)
	// a real netlink.Addr carries the interface's full IP, not the network
	ipNet := &net.IPNet{IP: net.ParseIP("10.250.0.142"), Mask: parsed.Mask}

	network, err := NewNetwork(&NetworkConfig{DisableNewNetwork: true})
	require.NoError(t, err)
	network.SetEndpoints([]Endpoint{&VethEndpoint{
		EndpointType: VethEndpointType,
		NetPair: NetworkInterfacePair{
			TapInterface: TapInterface{
				ID:   "tap-0",
				Name: "tap0_kata",
				TAPIface: NetworkInterface{
					Name:     "tap0_kata",
					HardAddr: "fa:b0:00:22:c6:31",
				},
			},
			VirtIface: NetworkInterface{Name: "eth0"},
		},
		EndpointProperties: NetworkInfo{Addrs: []netlink.Addr{{IPNet: ipNet}}},
	}})
	agent := &personalizationNetworkAgent{mockAgent: &mockAgent{}}
	s := &Sandbox{
		id: "new-target", agent: agent, network: network,
		config: &SandboxConfig{RestoreConfig: &VMRestoreConfig{PendingWorkloadGuestID: "saved-workload"}},
	}

	require.NoError(t, (&kataAgent{}).PersonalizeRestoredSandbox(context.Background(), s))

	require.GreaterOrEqual(t, len(agent.commands), 3,
		"hostname, machine-id and network identity must all be personalized")
	// hostname, machine-id keep their existing contract
	require.Equal(t, []string{"hostname", "new-target"}, agent.commands[0])
	require.Equal(t, "sh", agent.commands[1][0], "machine-id rewrite stays a shell command")
	// network rewrite command(s) follow machine-id; each retargets one endpoint
	require.Equal(t, "sh", agent.commands[2][0], "network rewrite must be a shell pipeline")
	require.Equal(t, "-c", agent.commands[2][1])
	script := agent.commands[2][2]
	for _, want := range []string{
		"ip link set dev eth0 down",
		"ip link set dev eth0 address fa:b0:00:22:c6:31",
		"ip addr flush dev eth0",
		"ip addr add 10.250.0.142/16 dev eth0",
		"ip link set dev eth0 up",
	} {
		require.Contains(t, script, want, "guest rewrite script must %s", want)
	}
	require.Equal(t, 3, len(agent.commands), "one endpoint => exactly one rewrite exec")
}

// Endpoints with no guest-usable identity (no address, no MAC) must not
// produce a rewrite that would wipe the guest link's configuration.
func TestPersonalizeRestoredSandboxSkipsIdentitylessEndpoints(t *testing.T) {
	network, err := NewNetwork(&NetworkConfig{DisableNewNetwork: true})
	require.NoError(t, err)
	network.SetEndpoints([]Endpoint{&VethEndpoint{
		EndpointType: VethEndpointType,
		NetPair: NetworkInterfacePair{
			VirtIface: NetworkInterface{Name: "eth0"},
		},
	}})
	agent := &personalizationNetworkAgent{mockAgent: &mockAgent{}}
	s := &Sandbox{
		id: "new-target", agent: agent, network: network,
		config: &SandboxConfig{RestoreConfig: &VMRestoreConfig{PendingWorkloadGuestID: "saved-workload"}},
	}

	require.NoError(t, (&kataAgent{}).PersonalizeRestoredSandbox(context.Background(), s))
	require.Len(t, agent.commands, 2, "only hostname and machine-id run")
}
