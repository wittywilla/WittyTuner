// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

package wittytuner

import (
	"bufio"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha1"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/url"
	"os"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

func init() {
	register(Driver{
		ID: "iptv", Name: "IPTV playlist (M3U)", Status: "tested",
		Description: "Channels from an M3U or M3U8 playlist, from an address or a file. Bring your own playlist: none is included.",
		Fields: []Field{
			{Key: "playlist", Label: "Playlist address or file", Kind: "url", Required: true, Help: "http(s):// address, or the full path of a file on the server."},
			{Key: "guide", Label: "Guide address (XMLTV)", Kind: "url", Help: "Optional. If empty, the guide address inside the playlist is used."},
			{Key: "userAgent", Label: "User agent", Kind: "text", Help: "Optional. A few providers ask for a particular one."},
			{Key: "streams", Label: "Streams at once", Kind: "number", Help: "Optional. Many providers allow only one or two."},
		},
		build: func(c Config, e Env) (Source, error) {
			p := strings.TrimSpace(c.Options["playlist"])
			if err := checkPlaylistPlace(p); err != nil {
				return nil, err
			}
			return &iptv{cfg: c, env: e, playlist: p}, nil
		},
	})
	register(Driver{
		ID: "stream", Name: "IPTV single stream", Status: "tested",
		Description: "One channel from one address: HTTP, HLS, RTSP, RTP or UDP.",
		Fields: []Field{
			{Key: "url", Label: "Stream address", Kind: "url", Required: true},
			{Key: "number", Label: "Channel number", Kind: "text"},
			{Key: "userAgent", Label: "User agent", Kind: "text"},
		},
		build: func(c Config, e Env) (Source, error) {
			u := strings.TrimSpace(c.Options["url"])
			if err := checkStreamURL(u, true); err != nil {
				return nil, err
			}
			return &iptv{cfg: c, env: e, single: u}, nil
		},
	})
}

const maxPlaylist = 64 << 20

func checkPlaylistPlace(p string) error {
	if strings.Contains(p, "://") {
		u, err := url.Parse(p)
		if err != nil || (u.Scheme != "http" && u.Scheme != "https") || u.Host == "" {
			return errors.New("playlists come from http(s) addresses or files on the server")
		}
		return nil
	}
	if st, err := os.Stat(p); err != nil || st.IsDir() {
		return errors.New("that playlist file was not found on the server")
	}
	return nil
}

// checkStreamURL allows the kinds of address FFmpeg should open for a channel.
// A playlist can come from anywhere, so nothing it lists may make the server
// read its own files or reach the cloud metadata addresses. local allows this
// machine (the owner typed the address, or the playlist itself is local).
func checkStreamURL(raw string, local bool) error {
	u, err := url.Parse(raw)
	if err != nil || u.Host == "" {
		return errors.New("that is not a stream address")
	}
	switch strings.ToLower(u.Scheme) {
	case "http", "https", "rtsp", "rtsps", "rtp", "udp", "rtmp", "rtmps", "srt":
	default:
		return fmt.Errorf("%s addresses are not allowed for channels", u.Scheme)
	}
	host := u.Hostname()
	ip := net.ParseIP(host)
	if ip != nil && ip.IsLinkLocalUnicast() {
		return errors.New("that address is not allowed for a channel")
	}
	if !local {
		if strings.EqualFold(host, "localhost") || (ip != nil && (ip.IsLoopback() || ip.IsUnspecified())) {
			return errors.New("a playlist from elsewhere may not point at this server")
		}
	}
	return nil
}

// checkOpening is checkStreamURL for a stream about to be opened, which can afford to ask
// where a name really leads. A playlist's thousands of channels can't.
//
// It looks once, apart from the connection, so a name that changes its answer gets round it. What
// holds is the client's check on each connection: the server's in internal/livetv, and HelperEnv
// in a helper. This gives a clear message early, and covers what FFmpeg opens by itself as far as
// it can.
func checkOpening(raw string, local bool) error {
	if err := checkStreamURL(raw, local); err != nil {
		return err
	}
	if local {
		return nil
	}
	u, err := url.Parse(raw)
	if err != nil {
		return errors.New("that is not a stream address")
	}
	host := u.Hostname()
	if net.ParseIP(host) != nil {
		return nil
	}
	// Go doesn't read these as addresses and the C library does, so what FFmpeg opens could be
	// this machine: 2130706433, 127.1, 0x7f.1. No real name ends in a number.
	if numericName(host) {
		return errors.New("a playlist from elsewhere may not point at this server")
	}
	ips, err := lookupHost(strings.TrimSuffix(host, "."))
	if err != nil {
		return nil // it leads nowhere from here; going through a proxy, it might yet lead somewhere fine
	}
	for _, ip := range ips {
		if ip.IsLoopback() || ip.IsUnspecified() || ip.IsLinkLocalUnicast() {
			return errors.New("a playlist from elsewhere may not point at this server")
		}
	}
	return nil
}

func numericName(host string) bool {
	last := strings.TrimSuffix(host, ".")
	if i := strings.LastIndexByte(last, '.'); i >= 0 {
		last = last[i+1:]
	}
	if rest, ok := strings.CutPrefix(strings.ToLower(last), "0x"); ok {
		last = rest
		for _, c := range last {
			if (c < '0' || c > '9') && (c < 'a' || c > 'f') {
				return false
			}
		}
		return true
	}
	if last == "" {
		return false
	}
	for _, c := range last {
		if c < '0' || c > '9' {
			return false
		}
	}
	return true
}

// noWayHome is a client that won't follow a redirect to this machine.
func noWayHome(c *http.Client) *http.Client {
	out := *c
	before := c.CheckRedirect
	out.CheckRedirect = func(req *http.Request, via []*http.Request) error {
		if err := checkOpening(req.URL.String(), false); err != nil {
			return err
		}
		if before != nil {
			return before(req, via)
		}
		if len(via) >= 10 {
			return errors.New("too many redirects")
		}
		return nil
	}
	return &out
}

// lookupHost is what a channel's name is asked of.
var lookupHost = func(host string) ([]net.IP, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	return net.DefaultResolver.LookupIP(ctx, "ip", host)
}

// M3UEntry is one channel of a playlist.
type M3UEntry struct {
	Channel
	URL string
}

// M3U is a parsed playlist.
type M3U struct {
	GuideURL string
	Entries  []M3UEntry
	Skipped  int // entries past MaxEntries, counted and left out
}

// MaxEntries is the most channels one playlist or provider gives: far more than the biggest real
// list, and it keeps a playlist of nothing but addresses from using gigabytes of memory.
const MaxEntries = 100_000

// webLogo keeps a playlist's logo only when it is a web address: a playlist has
// no business naming files on this machine.
func webLogo(s string) string {
	s = strings.TrimSpace(s)
	if l := strings.ToLower(s); strings.HasPrefix(l, "http://") || strings.HasPrefix(l, "https://") {
		return s
	}
	return ""
}

// ParseM3U reads an extended M3U playlist. Comments it does not understand are
// skipped, so one odd line does not lose a channel list.
func ParseM3U(r io.Reader) (*M3U, error) {
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 0, 64*1024), 2<<20)
	out := &M3U{}
	var cur *M3UEntry
	drm := ""
	num := 0
	first := true
	var catchupDefaults map[string]string // from #EXTM3U, for every channel that says nothing itself
	// What #EXTVLCOPT, #KODIPROP and #EXTHTTP lines say about the next address.
	var ua, ref string
	for sc.Scan() {
		line := strings.TrimSpace(sc.Text())
		if first {
			line = strings.TrimPrefix(line, "\xef\xbb\xbf")
			first = false
		}
		switch {
		case line == "":
		case strings.HasPrefix(line, "#EXTM3U"):
			attrs := parseAttrs(line[len("#EXTM3U"):])
			for _, k := range []string{"url-tvg", "x-tvg-url", "tvg-url"} {
				if v := attrs[k]; v != "" && out.GuideURL == "" {
					out.GuideURL, _, _ = strings.Cut(v, ",")
				}
			}
			catchupDefaults = attrs
		case strings.HasPrefix(line, "#EXTINF:"):
			head, title := splitExtinf(line[len("#EXTINF:"):])
			attrs := parseAttrs(head)
			cur = &M3UEntry{Channel: Channel{
				Name: firstNonEmpty(title, attrs["tvg-name"]), EPGID: attrs["tvg-id"], Logo: webLogo(attrs["tvg-logo"]),
				Group: attrs["group-title"], Number: firstNonEmpty(attrs["tvg-chno"], attrs["channel-number"]),
			}}
			cur.Catchup, cur.CatchupDays, cur.CatchupSource = m3uCatchup(attrs, catchupDefaults)
			cur.Language, cur.Country = clipAttr(attrs["tvg-language"]), clipAttr(attrs["tvg-country"])
			cur.GuideShift = guideShift(firstNonEmpty(attrs["tvg-shift"], catchupDefaults["tvg-shift"]))
			if v := firstNonEmpty(attrs["user-agent"], attrs["http-user-agent"]); v != "" {
				ua = v
			}
			if v := firstNonEmpty(attrs["http-referrer"], attrs["http-referer"], attrs["referrer"]); v != "" {
				ref = v
			}
		case strings.HasPrefix(line, "#EXTGRP:"):
			if cur != nil && cur.Group == "" {
				cur.Group = strings.TrimSpace(line[len("#EXTGRP:"):])
			}
		case strings.HasPrefix(line, "#"):
			l := strings.ToLower(line)
			// Licence lines mean a DRM-protected stream.
			if strings.Contains(l, "license_key") || strings.Contains(l, "license_type") || strings.Contains(l, "widevine") || strings.Contains(l, "playready") || strings.Contains(l, "fairplay") || strings.Contains(l, "clearkey") || strings.Contains(l, "drm") {
				drm = "the playlist lists a DRM licence for it"
			}
			if u, r := m3uHeaders(line); u != "" || r != "" {
				ua, ref = firstNonEmpty(u, ua), firstNonEmpty(r, ref)
			}
		default:
			if cur == nil {
				cur = &M3UEntry{}
			}
			// "address|User-Agent=…&Referer=…" names its headers after the address.
			if addr, opts, ok := strings.Cut(line, "|"); ok && strings.Contains(addr, "://") {
				line = strings.TrimSpace(addr)
				u, r := pipeHeaders(opts)
				ua, ref = firstNonEmpty(u, ua), firstNonEmpty(r, ref)
			}
			cur.UserAgent, cur.Referrer = clipHeader(ua), clipHeader(ref)
			ua, ref = "", ""
			cur.URL = line
			if cur.Name == "" {
				cur.Name = line
			}
			if cur.Number == "" {
				num++
				cur.Number = strconv.Itoa(num)
			}
			// Addresses often carry a login token that changes, and two entries
			// can share one (SD and HD names), so the name is part of the id.
			cur.ID = idOf(firstNonEmpty(cur.EPGID, line) + "|" + cur.Name)
			cur.Locator = line
			cur.Encrypted = drm
			if len(out.Entries) < MaxEntries {
				out.Entries = append(out.Entries, *cur)
			} else {
				out.Skipped++
			}
			cur = nil
			drm = ""
		}
	}
	return out, sc.Err()
}

// clipAttr keeps a playlist's word about a channel short.
func clipAttr(s string) string {
	s = strings.TrimSpace(s)
	if len(s) > 80 {
		s = s[:80]
	}
	return s
}

// clipHeader keeps a header value to one short line: a playlist can't add headers of its own
// by hiding a line break in one.
func clipHeader(s string) string {
	s = strings.TrimSpace(s)
	if i := strings.IndexAny(s, "\r\n\x00"); i >= 0 {
		s = s[:i]
	}
	if len(s) > 512 {
		s = s[:512]
	}
	return s
}

// guideShift reads tvg-shift, in hours ("-1", "+2", "5.5"), as minutes within a day.
func guideShift(v string) int {
	f, err := strconv.ParseFloat(strings.TrimSpace(strings.Replace(v, ",", ".", 1)), 64)
	if err != nil || f < -24 || f > 24 {
		return 0
	}
	return int(f * 60)
}

// m3uHeaders reads the user agent and referrer a comment line sets for the next address:
// #EXTVLCOPT:http-user-agent=…, #EXTVLCOPT:http-referrer=…, #KODIPROP's stream_headers and
// #EXTHTTP:{"User-Agent": …}.
func m3uHeaders(line string) (ua, ref string) {
	tag, rest, ok := strings.Cut(line, ":")
	if !ok {
		return "", ""
	}
	switch strings.ToUpper(tag) {
	case "#EXTVLCOPT":
		k, v, _ := strings.Cut(rest, "=")
		switch strings.ToLower(strings.TrimSpace(k)) {
		case "http-user-agent":
			return v, ""
		case "http-referrer", "http-referer":
			return "", v
		}
	case "#KODIPROP":
		k, v, _ := strings.Cut(rest, "=")
		if strings.HasSuffix(strings.ToLower(strings.TrimSpace(k)), ".stream_headers") {
			return pipeHeaders(v)
		}
	case "#EXTHTTP":
		var h map[string]string
		if json.Unmarshal([]byte(rest), &h) == nil {
			for k, v := range h {
				switch strings.ToLower(k) {
				case "user-agent":
					ua = v
				case "referer", "referrer":
					ref = v
				}
			}
		}
	}
	return ua, ref
}

// pipeHeaders reads "User-Agent=…&Referer=…", as written after an address's "|".
func pipeHeaders(s string) (ua, ref string) {
	for _, part := range strings.Split(s, "&") {
		k, v, _ := strings.Cut(part, "=")
		if dv, err := url.QueryUnescape(v); err == nil {
			v = dv
		}
		switch strings.ToLower(strings.TrimSpace(k)) {
		case "user-agent":
			ua = v
		case "referer", "referrer":
			ref = v
		}
	}
	return ua, ref
}

func idOf(s string) string {
	h := sha1.Sum([]byte(s))
	return hex.EncodeToString(h[:8])
}

func firstNonEmpty(v ...string) string {
	for _, s := range v {
		if s != "" {
			return s
		}
	}
	return ""
}

// splitExtinf separates the duration and attributes from the title: the title
// follows the first comma outside quotes.
func splitExtinf(s string) (head, title string) {
	quoted := false
	for i, c := range s {
		switch c {
		case '"':
			quoted = !quoted
		case ',':
			if !quoted {
				return s[:i], strings.TrimSpace(s[i+1:])
			}
		}
	}
	return s, ""
}

// parseAttrs reads key="value" pairs.
func parseAttrs(s string) map[string]string {
	out := map[string]string{}
	for {
		i := strings.Index(s, `="`)
		if i < 0 {
			return out
		}
		start := strings.LastIndexAny(s[:i], " \t") + 1
		key := strings.ToLower(s[start:i])
		rest := s[i+2:]
		j := strings.IndexByte(rest, '"')
		if j < 0 {
			return out
		}
		out[key] = rest[:j]
		s = rest[j+1:]
	}
}

type iptv struct {
	cfg      Config
	env      Env
	playlist string
	single   string
	guide    string
}

func (s *iptv) Info() Info {
	i := Info{Driver: "iptv", Name: s.cfg.Name, GuideURL: firstNonEmpty(s.cfg.Options["guide"], s.guide)}
	i.MaxStreams, _ = strconv.Atoi(s.cfg.Options["streams"])
	if s.single != "" {
		i.Driver = "stream"
	}
	return i
}

func (s *iptv) localPlaylist() bool { return LocalPlaylist(s.playlist) }

func (s *iptv) load(ctx context.Context) (*M3U, error) {
	var r io.ReadCloser
	if strings.Contains(s.playlist, "://") {
		req, err := http.NewRequestWithContext(ctx, "GET", s.playlist, nil)
		if err != nil {
			return nil, err
		}
		if ua := s.cfg.Options["userAgent"]; ua != "" {
			req.Header.Set("User-Agent", ua)
		}
		res, err := s.env.http().Do(req)
		if err != nil {
			return nil, fmt.Errorf("the playlist could not be fetched: %w", withoutAddress(err))
		}
		if res.StatusCode != 200 {
			res.Body.Close()
			return nil, fmt.Errorf("the playlist could not be fetched: the server answered %s", res.Status)
		}
		r = res.Body
	} else {
		f, err := os.Open(s.playlist)
		if err != nil {
			return nil, err
		}
		r = f
	}
	defer r.Close()
	body := bufio.NewReader(io.LimitReader(r, maxPlaylist))
	var src io.Reader = body
	if m, _ := body.Peek(2); len(m) == 2 && m[0] == 0x1f && m[1] == 0x8b {
		gz, err := gzip.NewReader(body)
		if err != nil {
			return nil, err
		}
		defer gz.Close()
		src = io.LimitReader(gz, maxPlaylist)
	}
	return ParseM3U(src)
}

func (s *iptv) Channels(ctx context.Context) ([]Channel, error) {
	if s.single != "" {
		name := firstNonEmpty(s.cfg.Name, "Stream")
		return []Channel{{ID: idOf(s.single), Number: firstNonEmpty(s.cfg.Options["number"], "1"), Name: name, Locator: s.single}}, nil
	}
	m, err := s.load(ctx)
	if err != nil {
		return nil, err
	}
	s.guide = m.GuideURL
	if m.Skipped > 0 {
		s.env.logger().WarnContext(ctx, "the playlist lists more channels than WittyTuner reads: the rest were left out", "tuner", s.cfg.Name, "kept", len(m.Entries), "leftOut", m.Skipped)
	}
	local := s.localPlaylist()
	out := make([]Channel, 0, len(m.Entries))
	at := make(map[string]int, len(m.Entries))
	for _, e := range m.Entries {
		if checkStreamURL(e.URL, local) != nil {
			continue
		}
		// The same channel listed again at another address is a fallback for it, tried when the
		// first won't open, rather than a second channel of the same name.
		if i, ok := at[e.ID]; ok {
			if e.URL != out[i].Locator && len(out[i].Alternates) < maxAlternates && !slices.Contains(out[i].Alternates, e.URL) {
				out[i].Alternates = append(out[i].Alternates, e.URL)
			}
			continue
		}
		at[e.ID] = len(out)
		out = append(out, e.Channel)
	}
	if len(out) == 0 {
		return nil, errors.New("no usable channels in that playlist")
	}
	return out, nil
}

func (s *iptv) Scan(ctx context.Context, _ ScanOptions, p func(Progress)) ([]Channel, error) {
	return noScan(s, ctx, p)
}

func (s *iptv) Close() error { return nil }

// Open starts a stream. Plain MPEG-TS over HTTP comes through here, so the
// guard can watch it; HLS is checked for encryption first and handed to
// FFmpeg, without the crypto protocol it would need to decrypt anything.
func (s *iptv) Open(ctx context.Context, ch Channel) (*Stream, error) {
	local := s.single != "" || s.localPlaylist()
	// The tuner's own user agent is for the playlist; one the playlist names for a channel wins.
	ua := firstNonEmpty(ch.UserAgent, s.cfg.Options["userAgent"])
	var headers http.Header
	if ch.Referrer != "" {
		headers = http.Header{"Referer": {ch.Referrer}}
	}
	st, err := openAddress(ctx, s.env, ch, local, ua, headers)
	if err == nil || ch.ArchiveStart != 0 {
		return st, err
	}
	// Other addresses for the same channel, in the playlist's order, when the first one is down.
	// An encrypted stream is never a reason to look elsewhere: it is the answer.
	first := err
	for _, alt := range ch.Alternates {
		if IsEncrypted(err) || ctx.Err() != nil {
			break
		}
		c := ch
		c.Locator = alt
		if st, err = openAddress(ctx, s.env, c, local, ua, headers); err == nil {
			s.env.logger().InfoContext(ctx, "a channel's first address didn't open, so another one is playing", "topic", "tuner", "channel", ch.Name, "why", first)
			return st, nil
		}
	}
	if IsEncrypted(err) {
		return nil, err
	}
	return nil, first
}

// maxAlternates is how many other addresses one channel keeps.
const maxAlternates = 4

// openAddress opens a channel's address, or the address of what it showed earlier when
// the host asks for that. Whichever it is, it's held to the same rules: local says
// the owner chose where the channel list came from, so it may lead home.
func openAddress(ctx context.Context, env Env, ch Channel, local bool, ua string, headers http.Header) (*Stream, error) {
	if ch.Encrypted != "" {
		return nil, &EncryptedError{ch.Name, ch.Encrypted}
	}
	if ch.ArchiveStart != 0 {
		addr, err := ArchiveURL(ch, timeNow())
		if err != nil {
			return nil, err
		}
		ch.Locator = addr
	}
	if err := checkOpening(ch.Locator, local); err != nil {
		return nil, err
	}
	u, _ := url.Parse(ch.Locator)
	switch strings.ToLower(u.Scheme) {
	case "http", "https":
		if !local {
			env.HTTP, env.Stream, env.refuseHere = noWayHome(env.http()), noWayHome(env.stream()), true
		}
		return openHTTPStream(ctx, env, ch, ua, headers)
	// A relay turns the rest into MPEG-TS, so the guard can read them too.
	case "rtp", "udp":
		return relay(ctx, env, []string{"-protocol_whitelist", "udp,rtp", "-i", ch.Locator})
	case "rtmp", "rtmps":
		return relay(ctx, env, []string{"-protocol_whitelist", "rtmp,rtmps,tcp,tls", "-i", ch.Locator})
	case "srt":
		// A passphrase here would have FFmpeg decrypting the stream.
		if u.Query().Has("passphrase") {
			return nil, &EncryptedError{ch.Name, "its address asks for a decryption passphrase"}
		}
		return relay(ctx, env, []string{"-protocol_whitelist", "srt,udp", "-i", ch.Locator})
	default:
		return relay(ctx, env, []string{"-rtsp_transport", "tcp", "-protocol_whitelist", "rtsp,rtsps,rtp,udp,tcp,tls", "-i", ch.Locator})
	}
}

// httpInput builds FFmpeg's options for an HTTP(S) address, leaving out the crypto
// protocol. That isn't enough by itself: with these options the FFmpeg builds we ship
// and Ubuntu's still ask for the key of AES-128 and SAMPLE-AES playlists, and no option
// of their HLS demuxer turns that off. What keeps encrypted HLS out is reading the
// playlists ourselves, on opening and again while the stream runs (hlsRecheck).
func httpInput(addr, ua string, headers http.Header) []string {
	in := []string{"-protocol_whitelist", "http,https,tcp,tls", "-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "5"}
	if ua != "" {
		in = append(in, "-user_agent", ua)
	}
	if len(headers) > 0 {
		var b strings.Builder
		for k, vs := range headers {
			for _, v := range vs {
				b.WriteString(k + ": " + v + "\r\n")
			}
		}
		in = append(in, "-headers", b.String())
	}
	return append(in, "-i", addr)
}

// streamProbeTimeout is how long working out what a stream is may take: its first bytes, its
// playlist and every variant's. A server that sends its headers and then nothing would otherwise
// hold the opening, and the tuner with it, until the module stopped. A variable for tests.
var streamProbeTimeout = 20 * time.Second

// errStalled: the stream's server answered, then sent nothing more in time.
var errStalled = errors.New("the stream's server answered, then sent nothing for a while: the channel may be off the air")

// openHTTPStream reads the start of an address to see what it is.
func openHTTPStream(ctx context.Context, env Env, ch Channel, ua string, headers http.Header) (*Stream, error) {
	// The request keeps ctx: a raw MPEG-TS body is read on long after the probe. The variants of
	// a playlist are checked within the probe's time.
	probe, cancel := context.WithTimeout(ctx, streamProbeTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, "GET", ch.Locator, nil)
	if err != nil {
		return nil, err
	}
	for k, vs := range headers {
		req.Header[k] = vs
	}
	if ua != "" {
		req.Header.Set("User-Agent", ua)
	}
	res, err := env.stream().Do(req)
	if err != nil {
		return nil, fmt.Errorf("the stream could not be reached: %w", withoutAddress(err))
	}
	if res.StatusCode == 503 || res.StatusCode == 429 {
		res.Body.Close()
		return nil, ErrBusy
	}
	if res.StatusCode != 200 {
		res.Body.Close()
		return nil, streamStatusError(res.Status, res.StatusCode)
	}
	// The body is read on past the probe for raw MPEG-TS, so it can't be tied to ctx: a timer
	// closes it instead if the probe's reads take too long, and stops once they're done.
	var stalled atomic.Bool
	timer := time.AfterFunc(streamProbeTimeout, func() { stalled.Store(true); res.Body.Close() })
	defer timer.Stop()
	head := make([]byte, 4096)
	n, _ := io.ReadFull(res.Body, head)
	head = head[:n]
	if stalled.Load() {
		return nil, errStalled
	}
	ct := strings.ToLower(res.Header.Get("Content-Type"))
	// DTCP-IP: a licensed device sending a stream that only a licensed player
	// may open. It reached us still protected, so it stays that way.
	if strings.Contains(ct, "dtcp") {
		res.Body.Close()
		return nil, &EncryptedError{ch.Name, "the device sends it copy protected"}
	}
	if bytes.Contains(head, []byte("<MPD")) {
		rest, _ := io.ReadAll(io.LimitReader(res.Body, 2<<20))
		res.Body.Close()
		if stalled.Load() {
			return nil, errStalled
		}
		if bytes.Contains(append(head, rest...), []byte("ContentProtection")) {
			return nil, &EncryptedError{ch.Name, "its DASH manifest uses DRM"}
		}
		return &Stream{Input: httpInput(ch.Locator, ua, headers), Verified: true}, nil
	}
	isHLS := bytes.HasPrefix(bytes.TrimPrefix(head, []byte("\xef\xbb\xbf")), []byte("#EXTM3U")) || strings.Contains(ct, "mpegurl")
	if isHLS {
		rest, _ := io.ReadAll(io.LimitReader(res.Body, 2<<20))
		res.Body.Close()
		if stalled.Load() {
			return nil, errStalled
		}
		all := append(head, rest...)
		if why := hlsProtection(all); why != "" {
			return nil, &EncryptedError{ch.Name, why}
		}
		// FFmpeg may pick any variant, so every one has to be clear. "Verified" is only
		// for a stream that was read all the way through.
		whole := len(rest) < 2<<20
		variants := hlsVariants(all)
		if len(variants) > maxHLSVariants {
			variants, whole = variants[:maxHLSVariants], false
		}
		gone := 0 // variants the stream's server says aren't there
		for _, v := range variants {
			if env.refuseHere {
				bu, err := url.Parse(ch.Locator)
				if err == nil {
					if ru, err := bu.Parse(v); err == nil {
						if err := checkOpening(ru.String(), false); err != nil {
							return nil, err
						}
					}
				}
			}
			why, read, status := checkVariant(probe, env, ch.Locator, v, ua, headers)
			if probe.Err() != nil {
				return nil, errStalled
			}
			if why != "" {
				return nil, &EncryptedError{ch.Name, why}
			}
			if status == http.StatusNotFound || status == http.StatusGone {
				gone++
			}
			whole = whole && read
		}
		// Every picture it offers is missing: say so now, rather than leave a player waiting.
		if len(variants) > 0 && gone == len(variants) {
			return nil, fmt.Errorf("the channel's playlist names video that isn't there (404). The channel may be off the air, or its address out of date")
		}
		return &Stream{Input: httpInput(ch.Locator, ua, headers), Verified: whole, Recheck: hlsRecheck(env, ch.Locator, ua, headers)}, nil
	}
	if n >= 188 && head[0] == 0x47 && (n < 376 || head[188] == 0x47) {
		// Raw MPEG-TS: read on, starting with what was already read.
		if !timer.Stop() {
			return nil, errStalled
		}
		return guarded(&prefixed{Reader: io.MultiReader(bytes.NewReader(head), res.Body), c: res.Body}), nil
	}
	res.Body.Close()
	if n == 0 {
		return nil, errStalled
	}
	return &Stream{Input: httpInput(ch.Locator, ua, headers)}, nil
}

type prefixed struct {
	io.Reader
	c io.Closer
}

func (p *prefixed) Close() error { return p.c.Close() }

// maxHLSVariants is more variants than a real channel has, each one a request.
const maxHLSVariants = 32

// readPlaylist fetches a playlist. What arrived comes back even with an error: a key in
// a playlist that was cut short, or came with a bad status, is still a key.
func readPlaylist(ctx context.Context, env Env, addr, ua string, headers http.Header) ([]byte, error) {
	req, err := http.NewRequestWithContext(ctx, "GET", addr, nil)
	if err != nil {
		return nil, err
	}
	for k, vs := range headers {
		req.Header[k] = vs
	}
	if ua != "" {
		req.Header.Set("User-Agent", ua)
	}
	res, err := env.http().Do(req)
	if err != nil {
		return nil, withoutAddress(err)
	}
	defer res.Body.Close()
	b, err := io.ReadAll(io.LimitReader(res.Body, maxPlaylistRead))
	switch {
	case err != nil:
		return b, err
	case res.StatusCode != http.StatusOK:
		return b, statusError(res.StatusCode)
	case len(b) >= maxPlaylistRead:
		return b, errors.New("the playlist is too long to read")
	}
	return b, nil
}

const maxPlaylistRead = 2 << 20

// variantURL resolves a variant against its master, for HTTP(S) only.
func variantURL(base, v string) (string, bool) {
	bu, err := url.Parse(base)
	if err != nil {
		return "", false
	}
	ru, err := bu.Parse(v)
	if err != nil || (ru.Scheme != "http" && ru.Scheme != "https") {
		return "", false
	}
	return ru.String(), true
}

// checkVariant says why one variant can't be played, or "", and whether it was read:
// one that wasn't has said nothing either way.
func checkVariant(ctx context.Context, env Env, base, v, ua string, headers http.Header) (why string, read bool, status int) {
	addr, ok := variantURL(base, v)
	if !ok {
		return "", false, 0
	}
	b, err := readPlaylist(ctx, env, addr, ua, headers)
	if why := hlsProtection(b); why != "" {
		return why, true, 0
	}
	var se statusError
	if errors.As(err, &se) {
		status = int(se)
	}
	return "", err == nil, status
}

// statusError is a playlist's answer that wasn't 200.
type statusError int

func (e statusError) Error() string {
	return fmt.Sprintf("the playlist answered %d %s", int(e), http.StatusText(int(e)))
}

// How often a live playlist is read again: as often as it changes, which its target
// duration says, within these. A small request, and at most a few per check.
const (
	hlsRecheckMax       = 30 * time.Second
	hlsVariantsPerCheck = 4
)

var hlsRecheckMin = 5 * time.Second

var hlsTarget = regexp.MustCompile(`(?m)^#EXT-X-TARGETDURATION:\s*(\d+)`)

// hlsRecheck reads a stream's playlists again, as a key can first appear long after
// opening. A master with many variants has a few read each time, in turn.
func hlsRecheck(env Env, locator, ua string, headers http.Header) func(context.Context) (string, time.Duration, error) {
	var mu sync.Mutex
	turn := 0
	wait := hlsRecheckMin
	learn := func(b []byte) {
		if m := hlsTarget.FindSubmatch(b); m != nil {
			if sec, err := strconv.Atoi(string(m[1])); err == nil && sec >= 0 && sec < 3600 {
				wait = min(max(time.Duration(sec)*time.Second, hlsRecheckMin), hlsRecheckMax)
			}
		}
	}
	return func(ctx context.Context) (string, time.Duration, error) {
		mu.Lock()
		defer mu.Unlock()
		b, err := readPlaylist(ctx, env, locator, ua, headers)
		if why := hlsProtection(b); why != "" {
			return why, 0, nil
		}
		if err != nil {
			return "", wait, err
		}
		learn(b)
		variants := hlsVariants(b)
		var failed error
		for i := range min(len(variants), hlsVariantsPerCheck) {
			addr, ok := variantURL(locator, variants[(turn+i)%len(variants)])
			if !ok {
				continue
			}
			// The master was checked on opening, and a new one may name somewhere new.
			if env.refuseHere {
				if u, e := url.Parse(addr); e != nil || !sameHost(u, locator) {
					if e := checkOpening(addr, false); e != nil {
						failed = e
						continue
					}
				}
			}
			b, err := readPlaylist(ctx, env, addr, ua, headers)
			if why := hlsProtection(b); why != "" {
				return why, 0, nil
			}
			if err != nil {
				failed = err
				continue
			}
			learn(b)
		}
		turn += hlsVariantsPerCheck
		return "", wait, failed
	}
}

func sameHost(u *url.URL, other string) bool {
	o, err := url.Parse(other)
	return err == nil && strings.EqualFold(u.Host, o.Host)
}

// relay runs FFmpeg to bring a stream to MPEG-TS without converting anything.
func relay(ctx context.Context, env Env, input []string) (*Stream, error) {
	if env.FFmpeg == "" {
		return nil, errors.New("FFmpeg is needed for this stream")
	}
	args := append([]string{"-hide_banner", "-loglevel", "error", "-nostdin"}, input...)
	args = append(args, "-map", "0", "-c", "copy", "-f", "mpegts", "pipe:1")
	ctx, cancel := context.WithCancel(ctx)
	cmd := env.command(ctx, env.FFmpeg, args...)
	stderr := &stderrTail{}
	cmd.Stderr = stderr
	cmd.WaitDelay = 2 * time.Second // a child holding stderr open mustn't hold Close
	out, err := cmd.StdoutPipe()
	if err != nil {
		cancel()
		return nil, err
	}
	if err := cmd.Start(); err != nil {
		cancel()
		return nil, err
	}
	return guarded(&procReader{ReadCloser: out, cancel: cancel, wait: cmd.Wait, ctx: ctx, log: env.logger(), what: "ffmpeg", stderr: stderr, started: time.Now()}), nil
}

type procReader struct {
	io.ReadCloser
	cancel context.CancelFunc
	wait   func() error

	ctx      context.Context
	log      *slog.Logger
	what     string
	stderr   *stderrTail
	started  time.Time
	ended    atomic.Bool // what it was writing ran out before anyone closed it
	waitOnce sync.Once
}

func (p *procReader) Read(b []byte) (int, error) {
	n, err := p.ReadCloser.Read(b)
	if err != nil {
		p.ended.Store(true)
	}
	return n, err
}

// Close stops the process, and says how it ended if that wasn't this.
func (p *procReader) Close() error {
	ownAccord := p.ended.Load() && p.ctx.Err() == nil
	p.cancel()
	err := p.ReadCloser.Close()
	p.waitOnce.Do(func() {
		werr := p.wait()
		lv := slog.LevelDebug
		if ownAccord && werr != nil {
			lv = slog.LevelWarn
		}
		p.log.Log(p.ctx, lv, "process ended", "topic", "tuner", "process", p.what, "err", werr, "stderr", p.stderr.String(),
			"ran", time.Since(p.started).Round(time.Millisecond).String())
	})
	return err
}

// stderrTail keeps the end of what a process prints, whatever it prints.
type stderrTail struct {
	mu sync.Mutex
	b  []byte
}

const stderrKeep = 8 << 10

func (t *stderrTail) Write(p []byte) (int, error) {
	t.mu.Lock()
	defer t.mu.Unlock()
	n := len(p)
	if len(p) >= stderrKeep {
		t.b, p = t.b[:0], p[len(p)-stderrKeep:]
	}
	t.b = append(t.b, p...)
	if len(t.b) > 2*stderrKeep {
		t.b = append(t.b[:0], t.b[len(t.b)-stderrKeep:]...)
	}
	return n, nil
}

func (t *stderrTail) String() string {
	t.mu.Lock()
	defer t.mu.Unlock()
	b := t.b
	if len(b) > stderrKeep {
		b = b[len(b)-stderrKeep:]
	}
	return strings.TrimSpace(string(b))
}

// basicAuth is the header for a login.
func basicAuth(user, pass string) http.Header {
	if user == "" {
		return nil
	}
	return http.Header{"Authorization": {"Basic " + base64.StdEncoding.EncodeToString([]byte(user+":"+pass))}}
}

// streamStatusError says what a stream's refusal means, and what might help.
func streamStatusError(status string, code int) error {
	switch {
	case code == 401 || code == 403:
		return fmt.Errorf("the stream refused this server (%s). The link may have expired, so refreshing the playlist can help, or the provider may want a particular user agent or referrer", status)
	case code == 404 || code == 410:
		return fmt.Errorf("the stream isn't there any more (%s). The playlist may be out of date: refresh it", status)
	case code >= 500:
		return fmt.Errorf("the provider's server had a problem (%s). Try again in a moment", status)
	}
	return fmt.Errorf("the stream answered %s", status)
}
