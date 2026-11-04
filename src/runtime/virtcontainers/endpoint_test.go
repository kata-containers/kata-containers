// Copyright (c) 2018 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"net"
	"os"
	"reflect"
	"testing"

	"github.com/stretchr/testify/assert"
)

func testEndpointTypeSet(t *testing.T, value string, expected EndpointType) {
	var endpointType EndpointType

	err := endpointType.Set(value)
	assert.NoError(t, err)
	assert.Equal(t, endpointType, expected)
}

func TestPhysicalEndpointTypeSet(t *testing.T) {
	testEndpointTypeSet(t, "physical", PhysicalEndpointType)
}

func TestVethEndpointTypeSet(t *testing.T) {
	testEndpointTypeSet(t, "virtual", VethEndpointType)
}

func TestVhostUserEndpointTypeSet(t *testing.T) {
	testEndpointTypeSet(t, "vhost-user", VhostUserEndpointType)
}

func TestMacvlanEndpointTypeSet(t *testing.T) {
	testEndpointTypeSet(t, "macvlan", MacvlanEndpointType)
}

func TestMacvtapEndpointTypeSet(t *testing.T) {
	testEndpointTypeSet(t, "macvtap", MacvtapEndpointType)
}

func TestVfioEndpointTypeSet(t *testing.T) {
	testEndpointTypeSet(t, "vfio", VfioEndpointType)
}

func TestEndpointTypeSetFailure(t *testing.T) {
	var endpointType EndpointType

	assert.Error(t, endpointType.Set("wrong-value"))
}

func testEndpointTypeString(t *testing.T, endpointType *EndpointType, expected string) {
	result := endpointType.String()
	assert.Equal(t, result, expected)
}

func TestPhysicalEndpointTypeString(t *testing.T) {
	endpointType := PhysicalEndpointType
	testEndpointTypeString(t, &endpointType, string(PhysicalEndpointType))
}

func TestVethEndpointTypeString(t *testing.T) {
	endpointType := VethEndpointType
	testEndpointTypeString(t, &endpointType, string(VethEndpointType))
}

func TestVhostUserEndpointTypeString(t *testing.T) {
	endpointType := VhostUserEndpointType
	testEndpointTypeString(t, &endpointType, string(VhostUserEndpointType))
}

func TestMacvlanEndpointTypeString(t *testing.T) {
	endpointType := MacvlanEndpointType
	testEndpointTypeString(t, &endpointType, string(MacvlanEndpointType))
}

func TestMacvtapEndpointTypeString(t *testing.T) {
	endpointType := MacvtapEndpointType
	testEndpointTypeString(t, &endpointType, string(MacvtapEndpointType))
}

func TestIncorrectEndpointTypeString(t *testing.T) {
	var endpointType EndpointType
	testEndpointTypeString(t, &endpointType, "")
}

func TestMakeNetworkInterfaceName(t *testing.T) {
	assert.Equal(t, "tap4_kata", makeNetworkInterfaceName("tap", 4, ""))
	assert.Equal(t, "br4_kata", makeNetworkInterfaceName("br", 4, ""))

	name1 := makeNetworkInterfaceName("tap", 4, "/var/run/netns/cni-12345678")
	name2 := makeNetworkInterfaceName("tap", 4, "/var/run/netns/cni-87654321")

	assert.NotEqual(t, "tap4_kata", name1)
	assert.NotEqual(t, name1, name2)
	assert.Regexp(t, `^tap4_[0-9a-f]+$`, name1)
	assert.Regexp(t, `^tap4_[0-9a-f]+$`, name2)
	assert.LessOrEqual(t, len(name1), maxNetworkInterfaceNameLength)
	assert.LessOrEqual(t, len(name2), maxNetworkInterfaceNameLength)

	longIndexName := makeNetworkInterfaceName("tap", 123456789012345, "/var/run/netns/cni-12345678")
	assert.Len(t, longIndexName, maxNetworkInterfaceNameLength)
	assert.Regexp(t, `^[0-9a-f]+$`, longIndexName)
}

func TestCreateNetworkInterfacePairUsesNetworkID(t *testing.T) {
	pair, err := createNetworkInterfacePair(4, "", "/var/run/netns/cni-12345678", DefaultNetInterworkingModel)
	assert.NoError(t, err)
	assert.Equal(t, makeNetworkInterfaceName("br", 4, "/var/run/netns/cni-12345678"), pair.Name)
	assert.Equal(t, makeNetworkInterfaceName("tap", 4, "/var/run/netns/cni-12345678"), pair.TAPIface.Name)
}

func TestSaveLoadIfPair(t *testing.T) {
	macAddr := net.HardwareAddr{0x02, 0x00, 0xCA, 0xFE, 0x00, 0x04}

	tmpfile, err := os.CreateTemp("", "vc-Save-Load-net-")
	assert.Nil(t, err)
	defer os.Remove(tmpfile.Name())

	netPair := &NetworkInterfacePair{
		TapInterface: TapInterface{
			ID:   "uniqueTestID-4",
			Name: "br4_kata",
			TAPIface: NetworkInterface{
				Name:     "tap4_kata",
				HardAddr: macAddr.String(),
			},
			VMFds:    []*os.File{tmpfile}, // won't be saved to disk
			VhostFds: []*os.File{tmpfile}, // won't be saved to disk
		},
		VirtIface: NetworkInterface{
			Name:     "eth4",
			HardAddr: macAddr.String(),
		},
		NetInterworkingModel: DefaultNetInterworkingModel,
	}

	// Save to disk then Load it back.
	savedIfPair := saveNetIfPair(netPair)
	loadedIfPair := loadNetIfPair(savedIfPair)

	// Since VMFds and VhostFds are't saved, netPair and loadedIfPair are not equal.
	assert.False(t, reflect.DeepEqual(netPair, loadedIfPair))

	netPair.VMFds = nil
	netPair.VhostFds = nil
	// They are equal now.
	assert.True(t, reflect.DeepEqual(netPair, loadedIfPair))
}
