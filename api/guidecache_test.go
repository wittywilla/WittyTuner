// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

package api

import (
	"context"
	"testing"
	"time"
)

// A search as someone types asked the server for the whole guide and built its index on every key
// (136 ms for 20,000 guide channels on a fast PC). What was read is used again for a while, and
// read afresh once a guide was fetched or the while is up.
func TestGuideIndexIsReadOnceForAWhile(t *testing.T) {
	m := &Manager{}
	ctx := context.Background()
	first, _, err := m.guideIndex(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 5; i++ {
		if x, _, _ := m.guideIndex(ctx); x != first {
			t.Fatal("the guide was read and indexed again straight away")
		}
	}
	m.forgetGuideIndex()
	if x, _, _ := m.guideIndex(ctx); x == first {
		t.Fatal("a fetched guide didn't make the next search read it again")
	}
	m.guide.at = time.Now().Add(-guideCacheFor - time.Second)
	old := m.guide.x
	if x, _, _ := m.guideIndex(ctx); x == old {
		t.Fatal("a guide read long ago was used again")
	}
}
