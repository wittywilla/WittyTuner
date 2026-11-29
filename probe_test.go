// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

package wittytuner

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

// Devices that answer the search but never the question (a TV or a NAS speaking SSDP) were asked
// one after another, two seconds each, so six of them used up the whole search before a tuner was
// asked. They're asked a few at a time now.
func TestTheSearchAsksDevicesTogether(t *testing.T) {
	var hosts []string
	for range 7 {
		silent := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			<-r.Context().Done()
		}))
		t.Cleanup(silent.Close)
		hosts = append(hosts, strings.TrimPrefix(silent.URL, "http://"))
	}
	tuner := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprint(w, `{"DeviceID":"1234ABCD","FriendlyName":"Box","ModelNumber":"HDTC-2US","TunerCount":2}`)
	}))
	t.Cleanup(tuner.Close)
	hosts = append(hosts, strings.TrimPrefix(tuner.URL, "http://"))

	// The search's own limit, less the second and a half spent listening.
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	start := time.Now()
	found := probeDevices(ctx, Env{}, hosts)
	took := time.Since(start)
	if len(found) != 1 || found[0].Name != "Box" {
		t.Fatalf("found %+v in %v", found, took)
	}
	if took > 5*time.Second {
		t.Fatalf("took %v: still one after another", took)
	}
}
