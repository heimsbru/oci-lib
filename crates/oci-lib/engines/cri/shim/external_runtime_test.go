//go:build linux

// SPDX-License-Identifier: Apache-2.0

package main

import (
	"slices"
	"testing"

	specs "github.com/opencontainers/runtime-spec/specs-go"
)

func TestRuntimeFlagsForSpecHostUdsGating(t *testing.T) {
	t.Setenv("ROK_OCI_RUNTIME_FLAGS", "")

	normal := runtimeFlagsForSpec("/run/state", "/bin/runsc", &specs.Spec{})
	if slices.Contains(normal, "--host-uds=open") {
		t.Fatalf("unexpected --host-uds=open for non-vulkan container: %v", normal)
	}

	vkSpec := &specs.Spec{
		Annotations: map[string]string{
			"io.ryd.vulkan.vtest": "true",
		},
	}
	vkFlags := runtimeFlagsForSpec("/run/state", "/bin/runsc", vkSpec)
	if !slices.Contains(vkFlags, "--host-uds=open") {
		t.Fatalf("expected --host-uds=open for vulkan runsc container, got %v", vkFlags)
	}

	otherBin := runtimeFlagsForSpec("/run/state", "/usr/bin/crun", vkSpec)
	if slices.Contains(otherBin, "--host-uds=open") {
		t.Fatalf("unexpected --host-uds=open for non-runsc binary: %v", otherBin)
	}

	t.Setenv("ROK_OCI_RUNTIME_FLAGS", "--network=host --host-uds=all")
	explicit := runtimeFlagsForSpec("/run/state", "/bin/runsc", vkSpec)
	if slices.Contains(explicit, "--host-uds=open") {
		t.Fatalf("must not duplicate --host-uds when explicitly configured: %v", explicit)
	}
}
