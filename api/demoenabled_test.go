// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

package api

import (
	"strconv"
	"testing"
	"time"
)

// The demo tuner, added as setup adds it, gives the server channels it can show straight away:
// Live TV said "No channels yet" until they were turned on by hand (WittyMediaServer #718).
func TestDemoTunerChannelsStartEnabled(t *testing.T) {
	h := newHarness(t)
	var tu Tuner
	if st := h.call("POST", "/tuners", map[string]any{"driver": "demo", "name": "Demo tuner", "options": map[string]string{}, "enabled": true}, true, &tu); st != 200 || tu.ID == 0 {
		t.Fatalf("adding the demo tuner: %d %+v", st, tu)
	}
	t.Cleanup(func() { h.call("DELETE", "/tuners/"+strconv.FormatInt(tu.ID, 10), nil, true, nil) })
	var all struct {
		Channels []struct {
			ID      int64 `json:"id"`
			Enabled *bool `json:"enabled"`
		} `json:"channels"`
	}
	deadline := time.Now().Add(20 * time.Second)
	for {
		h.serverCall("GET", "/tv/channels", nil, &all)
		if len(all.Channels) > 0 || time.Now().After(deadline) {
			break
		}
		time.Sleep(200 * time.Millisecond)
	}
	if len(all.Channels) == 0 {
		var list []Tuner
		h.call("GET", "/tuners", nil, true, &list)
		t.Fatalf("the server is given no channels from the demo tuner: tuners %+v", list)
	}
	for _, c := range all.Channels {
		if c.Enabled != nil && !*c.Enabled {
			t.Fatalf("channel %d starts off", c.ID)
		}
	}
}
