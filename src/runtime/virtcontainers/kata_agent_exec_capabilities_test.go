// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"testing"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	specs "github.com/opencontainers/runtime-spec/specs-go"
	"github.com/stretchr/testify/require"
)

// An exec that must alter host identity (restore personalization) needs
// capabilities beyond the workload's own set. types.Cmd carries them, but
// cmdToKataProcess dropping them on the floor reverts every such exec to the
// container init spec's capabilities (rustjail inherits them when the request
// has none), which for a default CRI container lacks CAP_SYS_ADMIN and makes
// `hostname <new>` fail with EPERM (run-6 rerun evidence).
func TestCmdToKataProcessMapsCapabilities(t *testing.T) {
	cmd := types.Cmd{
		Args: []string{"hostname", "new-target"},
		User: "0:0",
		Capabilities: &specs.LinuxCapabilities{
			Bounding:    []string{"CAP_SYS_ADMIN"},
			Effective:   []string{"CAP_SYS_ADMIN"},
			Permitted:   []string{"CAP_SYS_ADMIN"},
			Inheritable: []string{},
			Ambient:     []string{},
		},
	}
	process, err := cmdToKataProcess(cmd)
	require.NoError(t, err)
	require.NotNil(t, process.Capabilities, "exec capabilities must reach the guest agent")
	require.Equal(t, []string{"CAP_SYS_ADMIN"}, process.Capabilities.Effective)
	require.Equal(t, []string{"CAP_SYS_ADMIN"}, process.Capabilities.Bounding)
	require.Equal(t, []string{"CAP_SYS_ADMIN"}, process.Capabilities.Permitted)
}

// The hostname rewrite exec itself must request CAP_SYS_ADMIN: sethostname(2)
// requires it and the restored workload's default capability set does not
// carry it.
func TestPersonalizeHostnameExecRequestsSysAdmin(t *testing.T) {
	agent := &personalizationCapabilitiesAgent{mockAgent: &mockAgent{}, t: t}
	s := &Sandbox{id: "new-target", agent: agent,
		config: &SandboxConfig{Hostname: "new-target",
			RestoreConfig: &VMRestoreConfig{PendingWorkloadGuestID: "saved-workload"}}}
	require.NoError(t, (&kataAgent{}).PersonalizeRestoredSandbox(context.Background(), s))
	require.True(t, agent.hostnameSawSysAdmin, "hostname exec must carry CAP_SYS_ADMIN")
}

// On a read-only rootfs /etc/machine-id cannot be rewritten at all; the
// personalization must degrade to a warning instead of failing the restore
// (exit status 42 is the negotiated "unwritable" signal).
func TestPersonalizeMachineIDUnwritableDegrades(t *testing.T) {
	agent := &personalizationCapabilitiesAgent{mockAgent: &mockAgent{}, t: t, machineIDStatus: 42}
	s := &Sandbox{id: "new-target", agent: agent,
		config: &SandboxConfig{Hostname: "new-target",
			RestoreConfig: &VMRestoreConfig{PendingWorkloadGuestID: "saved-workload"}}}
	require.NoError(t, (&kataAgent{}).PersonalizeRestoredSandbox(context.Background(), s))
	require.True(t, agent.hostnameSawSysAdmin, "hostname rewrite must still run and succeed")
}

type personalizationCapabilitiesAgent struct {
	*mockAgent
	t                 *testing.T
	machineIDStatus   int32
	hostnameSawSysAdmin bool
}

func (a *personalizationCapabilitiesAgent) PersonalizeRestoredSandbox(ctx context.Context, s *Sandbox) error {
	return (&kataAgent{}).PersonalizeRestoredSandbox(ctx, s)
}

func (a *personalizationCapabilitiesAgent) exec(_ context.Context, _ *Sandbox, _ Container, cmd types.Cmd) (*Process, error) {
	process, err := cmdToKataProcess(cmd)
	if err != nil {
		return nil, err
	}
	if len(cmd.Args) > 0 && cmd.Args[0] == "hostname" {
		if process.Capabilities != nil {
			for _, c := range process.Capabilities.Effective {
				if c == "CAP_SYS_ADMIN" {
					a.hostnameSawSysAdmin = true
				}
			}
		}
	}
	return &Process{Token: "exec-" + cmd.Args[0]}, nil
}

func (a *personalizationCapabilitiesAgent) waitProcess(_ context.Context, _ *Container, token string) (int32, error) {
	if token == "exec-sh" {
		return a.machineIDStatus, nil
	}
	return 0, nil
}
