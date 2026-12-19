#!/usr/bin/env bats
# Copyright (c) 2026 The Kata Containers Authors
#
# SPDX-License-Identifier: Apache-2.0
#
# Helm template tests for how Prometheus finds kata-monitor:
# the pod annotations, the named metrics port and the optional PodMonitor.

load "${BATS_TEST_DIRNAME}/../../common.bash"
# shellcheck disable=SC2034 # read by ensure_helm in common.bash
repo_root_dir="${BATS_TEST_DIRNAME}/../../../"

source "${BATS_TEST_DIRNAME}/../kata-deploy/lib/helm-deploy.bash"

CHART_PATH="$(get_chart_path)"
RENDERED="${BATS_FILE_TMPDIR:-/tmp}/kata-monitor-scraping-rendered.yaml"
NAMESPACE="kata-monitor-ns"

setup_file() {
	ensure_helm
}

# Render the whole chart with kata-monitor on (can specify additional flags).
render_chart() {
	helm template kata-deploy "${CHART_PATH}" \
		--namespace "${NAMESPACE}" \
		--set image.reference=quay.io/kata-containers/kata-deploy \
		--set image.tag=latest \
		--set monitor.enabled=true \
		"$@" > "${RENDERED}"
}

monitor_ds() {
	yq "select(.kind == \"DaemonSet\" and .metadata.name == \"kata-monitor\") | ${1}" "${RENDERED}"
}

pod_monitor() {
	yq "select(.kind == \"PodMonitor\") | ${1}" "${RENDERED}"
}

annotation() {
	monitor_ds ".spec.template.metadata.annotations[\"${1}\"]"
}

assert_eq() {
	local actual="${1}" expected="${2}" what="${3}"
	if [[ "${actual}" != "${expected}" ]]; then
		echo "${what}: expected '${expected}', got '${actual}'" >&2
		return 1
	fi
}

# =============================================================================
# Pod annotations and metrics port
# =============================================================================

@test "kata-monitor: default scrape annotations and named metrics port" {
	render_chart

	assert_eq "$(annotation prometheus.io/scrape)" "true" "prometheus.io/scrape"
	assert_eq "$(annotation prometheus.io/scheme)" "http" "prometheus.io/scheme"
	assert_eq "$(annotation prometheus.io/port)" "8090" "prometheus.io/port"
	assert_eq "$(monitor_ds '.spec.template.spec.containers[0].ports[0].name')" "metrics" "port name"
	assert_eq "$(monitor_ds '.spec.template.spec.containers[0].ports[0].containerPort')" "8090" "containerPort"
}

@test "kata-monitor: TLS switches the scheme annotation and the port follows monitor.port" {
	render_chart \
		--set monitor.tls.secretName=kata-monitor-certs \
		--set monitor.port=8443

	assert_eq "$(annotation prometheus.io/scheme)" "https" "prometheus.io/scheme"
	assert_eq "$(annotation prometheus.io/port)" "8443" "prometheus.io/port"
	assert_eq "$(monitor_ds '.spec.template.spec.containers[0].ports[0].containerPort')" "8443" "containerPort"
}

@test "kata-monitor: podAnnotations add keys and override the defaults" {
	local values_file
	values_file=$(mktemp)
	# Unquoted false is a YAML bool: sprig merge would drop it as empty.
	cat > "${values_file}" <<EOF
monitor:
  podAnnotations:
    prometheus.io/scrape: false
    prometheus.io/port: 9999
    example.com/owner: platform-team
EOF

	render_chart -f "${values_file}"
	rm -f "${values_file}"

	assert_eq "$(annotation prometheus.io/scrape)" "false" "prometheus.io/scrape"
	assert_eq "$(annotation prometheus.io/port)" "9999" "prometheus.io/port"
	assert_eq "$(annotation prometheus.io/scheme)" "http" "prometheus.io/scheme"
	assert_eq "$(annotation example.com/owner)" "platform-team" "example.com/owner"

	# The API server rejects annotations that are not strings.
	local tags
	tags=$(monitor_ds '.spec.template.metadata.annotations[] | tag' | sort -u)
	assert_eq "${tags}" '!!str' "annotation value types"
}

@test "kata-monitor: top-level podAnnotations do not reach kata-monitor" {
	render_chart --set-string podAnnotations.example\\.com/owner=platform-team

	assert_eq "$(annotation example.com/owner)" "null" "example.com/owner"
}

# =============================================================================
# PodMonitor
# =============================================================================

@test "PodMonitor: not rendered by default" {
	render_chart

	assert_eq "$(pod_monitor '.metadata.name')" "" "PodMonitor"
}

@test "PodMonitor: not rendered when kata-monitor itself is disabled" {
	render_chart \
		--set monitor.enabled=false \
		--set monitor.podMonitor.enabled=true

	assert_eq "$(pod_monitor '.metadata.name')" "" "PodMonitor"
}

@test "PodMonitor: values from a release without the new keys still render" {
	render_chart \
		--set monitor.podMonitor=null \
		--set monitor.podAnnotations=null

	assert_eq "$(pod_monitor '.metadata.name')" "" "PodMonitor"
	assert_eq "$(annotation prometheus.io/scrape)" "true" "prometheus.io/scrape"
}

@test "PodMonitor: labels cannot override the chart's own labels" {
	render_chart \
		--set monitor.podMonitor.enabled=true \
		--set monitor.podMonitor.labels.app\\.kubernetes\\.io/name=other \
		--set monitor.podMonitor.labels.release=prom

	local count
	count=$(awk '/^kind: PodMonitor$/ { pm = 1 } /^---$/ { pm = 0 } pm' "${RENDERED}" |
		grep -c '^    app.kubernetes.io/name:')
	assert_eq "${count}" "1" "app.kubernetes.io/name occurrences"
	assert_eq "$(pod_monitor '.metadata.labels["app.kubernetes.io/name"]')" "kata-monitor" "app.kubernetes.io/name"
	assert_eq "$(pod_monitor '.metadata.labels.release')" "prom" "labels.release"
}

@test "PodMonitor: selects the kata-monitor pods on their metrics port" {
	render_chart --set monitor.podMonitor.enabled=true

	assert_eq "$(pod_monitor '.apiVersion')" "monitoring.coreos.com/v1" "apiVersion"
	assert_eq "$(pod_monitor '.metadata.namespace')" "${NAMESPACE}" "namespace"

	# Every selector label must be on the DaemonSet pod template.
	local selector pod_labels label
	selector=$(pod_monitor '.spec.selector.matchLabels | to_entries | .[] | .key + "=" + .value')
	pod_labels=$(monitor_ds '.spec.template.metadata.labels | to_entries | .[] | .key + "=" + .value')
	[[ -n "${selector}" ]] || { echo "PodMonitor selector is empty" >&2; return 1; }
	while read -r label; do
		grep -qxF -- "${label}" <<< "${pod_labels}" || {
			echo "selector label ${label} not on kata-monitor pods" >&2
			return 1
		}
	done <<< "${selector}"

	# The endpoint port must name a port the container exposes.
	local port
	port=$(pod_monitor '.spec.podMetricsEndpoints[0].port')
	monitor_ds '.spec.template.spec.containers[].ports[].name' | grep -qxF -- "${port}" || {
		echo "endpoint port ${port} not exposed by kata-monitor" >&2
		return 1
	}

	assert_eq "$(pod_monitor '.spec.podMetricsEndpoints[0].path')" "/metrics" "path"
}

@test "PodMonitor: plain HTTP ignores tlsConfig" {
	render_chart \
		--set monitor.podMonitor.enabled=true \
		--set monitor.podMonitor.tlsConfig.insecureSkipVerify=true

	assert_eq "$(pod_monitor '.spec.podMetricsEndpoints[0].scheme')" "http" "scheme"
	assert_eq "$(pod_monitor '.spec.podMetricsEndpoints[0].tlsConfig')" "null" "tlsConfig"
}

@test "PodMonitor: TLS uses HTTPS and passes tlsConfig through" {
	local values_file
	values_file=$(mktemp)
	cat > "${values_file}" <<EOF
monitor:
  tls:
    secretName: kata-monitor-certs
  podMonitor:
    enabled: true
    tlsConfig:
      ca:
        secret:
          name: kata-monitor-ca
          key: ca.crt
EOF

	render_chart -f "${values_file}"
	rm -f "${values_file}"

	assert_eq "$(pod_monitor '.spec.podMetricsEndpoints[0].scheme')" "https" "scheme"
	assert_eq "$(pod_monitor '.spec.podMetricsEndpoints[0].tlsConfig.ca.secret.name')" "kata-monitor-ca" "tlsConfig CA secret"
}

@test "PodMonitor: optional fields are rendered only when set" {
	render_chart --set monitor.podMonitor.enabled=true

	local field
	for field in interval scrapeTimeout relabelings metricRelabelings; do
		assert_eq "$(pod_monitor ".spec.podMetricsEndpoints[0].${field}")" "null" "${field}"
	done

	local values_file
	values_file=$(mktemp)
	cat > "${values_file}" <<EOF
monitor:
  podMonitor:
    enabled: true
    labels:
      release: kube-prometheus-stack
    interval: 30s
    scrapeTimeout: 10s
    relabelings:
      - sourceLabels: [__meta_kubernetes_pod_node_name]
        targetLabel: node
    metricRelabelings:
      - sourceLabels: [__name__]
        regex: go_.*
        action: drop
EOF

	render_chart -f "${values_file}"
	rm -f "${values_file}"

	assert_eq "$(pod_monitor '.metadata.labels.release')" "kube-prometheus-stack" "labels.release"
	assert_eq "$(pod_monitor '.metadata.labels["app.kubernetes.io/name"]')" "kata-monitor" "default labels kept"
	assert_eq "$(pod_monitor '.spec.podMetricsEndpoints[0].interval')" "30s" "interval"
	assert_eq "$(pod_monitor '.spec.podMetricsEndpoints[0].scrapeTimeout')" "10s" "scrapeTimeout"
	assert_eq "$(pod_monitor '.spec.podMetricsEndpoints[0].relabelings[0].targetLabel')" "node" "relabelings"
	assert_eq "$(pod_monitor '.spec.podMetricsEndpoints[0].metricRelabelings[0].action')" "drop" "metricRelabelings"
}
