// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

package wittytuner

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

// A playlist of nothing but addresses made every line a channel, with no end: 8 MB of "a" lines
// took about 4 GB. Only the first MaxEntries are kept, and the rest are counted.
func TestM3UKeepsAtMostMaxEntries(t *testing.T) {
	extra := 1234
	m, err := ParseM3U(strings.NewReader(strings.Repeat("a\n", MaxEntries+extra)))
	if err != nil {
		t.Fatal(err)
	}
	if len(m.Entries) != MaxEntries || m.Skipped != extra {
		t.Fatalf("entries %d, skipped %d; want %d and %d", len(m.Entries), m.Skipped, MaxEntries, extra)
	}
}

// A stream that sends its headers and the start of a playlist, then nothing, held the opening,
// and with it the tuner, for good. Probing it now gives up.
func TestOpeningAStreamThatStallsGivesUp(t *testing.T) {
	was := streamProbeTimeout
	streamProbeTimeout = 300 * time.Millisecond
	defer func() { streamProbeTimeout = was }()
	release := make(chan struct{})
	defer close(release)
	for _, c := range []struct{ name, ct, first string }{
		{"a playlist", "application/vnd.apple.mpegurl", "#EXTM3U\n"},
		{"nothing at all", "video/mp2t", ""},
	} {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", c.ct)
			w.WriteHeader(200)
			io.WriteString(w, c.first)
			w.(http.Flusher).Flush()
			select {
			case <-release:
			case <-r.Context().Done():
			}
		}))
		done := make(chan error, 1)
		go func() {
			_, err := openHTTPStream(context.Background(), Env{}, Channel{Name: "Stalls", Locator: srv.URL + "/live.m3u8"}, "", nil)
			done <- err
		}()
		select {
		case err := <-done:
			if err == nil {
				t.Errorf("%s: a stream that sent nothing was opened", c.name)
			}
		case <-time.After(5 * time.Second):
			t.Errorf("%s: still opening after 5 s", c.name)
		}
		srv.CloseClientConnections()
		srv.Close()
	}
}

// A SAT>IP server's error page isn't a channel list: each line of it became a channel.
func TestSATIPPlaylistErrorPageIsNotChannels(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(404)
		io.WriteString(w, "<html>\n<body>Not found</body>\n</html>\n")
	}))
	defer srv.Close()
	s := &satip{cfg: Config{Options: map[string]string{"playlist": srv.URL + "/channels.m3u"}}, host: "127.0.0.1"}
	if got, err := s.Channels(context.Background()); err == nil {
		t.Fatalf("an error page gave %d channels", len(got))
	}
}
