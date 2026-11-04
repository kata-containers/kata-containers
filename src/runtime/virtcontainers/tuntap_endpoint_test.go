//go:build linux

// Copyright (c) 2026
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"net"
	"testing"

	"github.com/stretchr/testify/assert"
)

func TestCreateTuntapNetworkEndpointUsesNetworkID(t *testing.T) {
	const (
		idx       = 4
		networkID = "/var/run/netns/cni-12345678"
	)

	endpoint, err := createTuntapNetworkEndpoint(
		idx,
		"eth0",
		networkID,
		net.HardwareAddr{0x02, 0x00, 0xca, 0xfe, 0x00, 0x04},
		NetXConnectTCFilterModel,
	)
	assert.NoError(t, err)

	expectedTapName := makeNetworkInterfaceName("tap", idx, networkID)
	assert.Equal(t, expectedTapName, endpoint.NetPair.TAPIface.Name)
	assert.Equal(t, expectedTapName, endpoint.TuntapInterface.TAPIface.Name)
}
