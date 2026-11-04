// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"fmt"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/annotations"
)

// ValidateRestoreSource checks phase-two metadata against the identities retained
// by the restored VM, before adoption consumes the pending workload.
func (s *Sandbox) ValidateRestoreSource(source *RestoreSource) error {
	s.Lock()
	defer s.Unlock()

	if err := source.Validate(); err != nil {
		return err
	}
	if s.guestSandboxID != source.SandboxID || s.pendingWorkloadGuestID != source.Workload.GuestID || s.pendingWorkloadInitExecToken != source.Workload.InitExecToken {
		return fmt.Errorf("source identity conflicts with restored VM")
	}
	if len(s.containers) != 1 {
		return fmt.Errorf("source identity requires exactly one restored infra")
	}
	for _, c := range s.containers {
		if c == nil || c.config == nil || ContainerType(c.config.Annotations[annotations.ContainerTypeKey]) != PodSandbox || c.agentContainerID() != source.Infra.GuestID || c.process.Token != source.Infra.InitExecToken {
			return fmt.Errorf("source identity conflicts with restored infra")
		}
	}
	return nil
}

// GetRestoreSource exports guest identities from runtime state without assuming
// that host task IDs or init execution tokens equal guest container IDs.
func (s *Sandbox) GetRestoreSource(workloadID string) (*RestoreSource, error) {
	s.Lock()
	defer s.Unlock()

	if len(s.containers) != 2 {
		return nil, fmt.Errorf("source identity requires exactly one infra and one workload")
	}
	workload := s.containers[workloadID]
	if workload == nil || workload.config == nil || ContainerType(workload.config.Annotations[annotations.ContainerTypeKey]) != PodContainer {
		return nil, fmt.Errorf("source identity requires a CRI workload")
	}
	var infra *Container
	for id, c := range s.containers {
		if id != workloadID && c != nil && c.config != nil && ContainerType(c.config.Annotations[annotations.ContainerTypeKey]) == PodSandbox {
			infra = c
		}
	}
	if infra == nil {
		return nil, fmt.Errorf("missing infra source identity")
	}
	sandboxID := s.guestSandboxID
	if sandboxID == "" {
		sandboxID = s.id
	}
	source := &RestoreSource{
		SandboxID: sandboxID,
		Infra:     RestoreGuest{GuestID: infra.agentContainerID(), InitExecToken: infra.process.Token},
		Workload:  RestoreGuest{GuestID: workload.agentContainerID(), InitExecToken: workload.process.Token},
	}
	if err := source.Validate(); err != nil {
		return nil, err
	}
	return source, nil
}
