package main

import (
	"bytes"
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/quic-go/quic-go/http3"
)

func TestParams(t *testing.T) {
	for _, extra := range []string{`,"query":[]`, `,"headers":[{"name":"Transfer-Encoding","value":"chunked"}]`, `,"headers":[{"name":"X-Test","value":"a\r\nb"}]`, `,"method":"CONNECT"`, `,"method":"HEAD_0RTT"`, `,"maxBytesPerSecond":0`, `,"protocol":"h2c"`} {
		if _, bad := parseParameters("request", json.RawMessage(`{"url":"https://example.test/%2f?k=%2b","userAgent":"test"`+extra+`}`)); bad == nil {
			t.Fatal("accepted", extra)
		}
	}
	p, bad := parseParameters("request", json.RawMessage(`{"url":"https://example.test/%2f?k=%2b","userAgent":"test","maxBytesPerSecond":1}`))
	if bad != nil || p.target.RequestURI() != "/%2f?k=%2b" {
		t.Fatal(p, bad)
	}
}

func TestSignedURLAndRequestResponse(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		b, err := io.ReadAll(r.Body)
		if err != nil {
			t.Error(err)
		}
		if r.RequestURI != "/%2f?b=%2b&a=1&a=2" || string(b) != "abc" || r.Header.Get("User-Agent") != "fixture" {
			t.Error("request URL, UA, or body was changed")
		}
		w.Header().Add("X-Multi", "one")
		w.Header().Add("X-Multi", "two")
		w.WriteHeader(http.StatusTeapot)
		_, _ = io.WriteString(w, "ordinary non-2xx body")
	}))
	defer srv.Close()
	h := newHarness(t)
	h.open(1, "request", map[string]any{"url": srv.URL + "/%2f?b=%2b&a=1&a=2#ignored", "userAgent": "fixture", "method": "POST", "hasBody": true, "contentLength": 3})
	h.sendData(1, []byte("abc"))
	h.sendPacket(1, packet{Kind: "eof"})
	got := h.collect(1)
	var headers headersEvent
	if len(got.events) == 0 || json.Unmarshal(got.events[0], &headers) != nil || headers.Status != 418 || headers.Protocol != "HTTP/1.1" || !got.eof || got.failure != nil || string(got.data) != "ordinary non-2xx body" {
		t.Fatalf("unexpected request result: %+v", got)
	}
	var multi []string
	for _, f := range headers.Headers {
		if f.Name == "X-Multi" {
			multi = append(multi, f.Value)
		}
	}
	if strings.Join(multi, ",") != "one,two" {
		t.Fatal(multi)
	}
}

func TestSSECreditAndTrailers(t *testing.T) {
	allow := make(chan struct{})
	cancelled := make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.Header().Set("Trailer", "X-Complete")
		_, _ = io.WriteString(w, "data: live\n\n")
		w.(http.Flusher).Flush()
		select {
		case <-allow:
		case <-r.Context().Done():
			close(cancelled)
			return
		}
		for i := 0; i < 8; i++ {
			_, _ = w.Write(bytes.Repeat([]byte{'x'}, maxData))
			w.(http.Flusher).Flush()
		}
		w.Header().Set("X-Complete", "yes")
	}))
	defer srv.Close()
	h := newHarness(t)
	h.open(1, "request", map[string]any{"url": srv.URL, "userAgent": "fixture", "timeoutMs": 4000})
	f := h.read()
	if eventType(f.Packet.Value) != "headers" {
		t.Fatal(f)
	}
	f = h.read()
	b, _ := decodeData(f.Packet.Data)
	if string(b) != "data: live\n\n" {
		t.Fatal("SSE first event was not streamed")
	}
	close(allow)
	for i := 0; i < 2; i++ {
		if f = h.read(); f.Packet.Kind != "data" {
			t.Fatal(f)
		}
	}
	select {
	case <-h.out:
		t.Fatal("worker exceeded four initial credits")
	case <-time.After(60 * time.Millisecond):
	}
	for i := 0; i < 4; i++ {
		h.sendPacket(1, packet{Kind: "credit"})
	}
	got := h.collect(1)
	if len(got.data) == 0 || len(got.events) != 1 || eventType(got.events[0]) != "trailers" || !got.eof || got.failure != nil {
		t.Fatalf("bad trailer or EOF: %v %v %v", len(got.events), got.eof, got.failure)
	}
}

func TestRedirectStripsCrossOriginHeaders(t *testing.T) {
	target := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "" || r.Header.Get("Cookie") != "" || r.Header.Get("X-Custom-Key") != "" || r.Header.Get("User-Agent") != "fixture" {
			t.Error("cross-origin headers incorrect")
		}
		if r.RequestURI != "/signed%2f?z=%2b&a=2" {
			t.Error(r.RequestURI)
		}
		_, _ = io.WriteString(w, "ok")
	}))
	defer target.Close()
	redirect := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") == "" {
			t.Error("lost original or same-origin credentials")
		}
		if r.URL.Path == "/start" {
			http.Redirect(w, r, "/same", 302)
			return
		}
		http.Redirect(w, r, target.URL+"/signed%2f?z=%2b&a=2#ignored", 307)
	}))
	defer redirect.Close()
	h := newHarness(t)
	fields := []field{{"Authorization", "credential"}, {"Cookie", "secret"}, {"X-Custom-Key", "secret"}}
	h.open(1, "download", map[string]any{"url": redirect.URL + "/start", "userAgent": "fixture", "headers": fields})
	got := h.collect(1)
	if !got.eof || got.failure != nil || string(got.data) != "ok" || len(got.events) != 2 || eventType(got.events[1]) != "transferComplete" {
		t.Fatalf("bad redirect result: %+v", got)
	}
}

func TestMultipartAndUnknownOutcome(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/early" {
			w.WriteHeader(200)
			w.(http.Flusher).Flush()
			return
		}
		m, err := r.MultipartReader()
		if err != nil {
			t.Error(err)
			w.WriteHeader(400)
			return
		}
		part, err := m.NextPart()
		if err != nil {
			t.Error(err)
			w.WriteHeader(400)
			return
		}
		b, err := io.ReadAll(part)
		if err != nil || part.FormName() != "file" || part.FileName() != "sample.bin" || string(b) != "123456" || r.ContentLength <= 6 {
			t.Error("malformed multipart body", err)
		}
		if _, err := m.NextPart(); err != io.EOF {
			t.Error("missing multipart final delimiter", err)
		}
		w.WriteHeader(201)
	}))
	defer srv.Close()
	h := newHarness(t)
	h.open(1, "upload", map[string]any{"url": srv.URL, "userAgent": "fixture", "contentLength": 6, "multipart": formPart{FieldName: "file", FileName: "sample.bin"}})
	h.sendData(1, []byte("123456"))
	h.sendPacket(1, packet{Kind: "eof"})
	got := h.collect(1)
	var complete progressEvent
	if got.failure != nil || !got.eof || len(got.events) != 2 || json.Unmarshal(got.events[1], &complete) != nil || complete.Type != "transferComplete" || complete.BytesTransferred != 6 {
		t.Fatalf("bad upload result: %+v", got)
	}
	h.open(2, "upload", map[string]any{"url": srv.URL + "/early", "userAgent": "fixture", "contentLength": 6, "timeoutMs": 500})
	got = h.collect(2)
	if got.failure == nil || got.failure.Code != "outcomeUnknown" || got.eof {
		t.Fatalf("early receipt incorrectly treated as complete: %+v", got)
	}
	for _, event := range got.events {
		if eventType(event) == "transferComplete" {
			t.Fatal("early transfer complete")
		}
	}
}

func TestPacingAndCancellation(t *testing.T) {
	bps := uint64(1)
	p := newPacing(&bps)
	if p.chunk != 1 {
		t.Fatal(p.chunk)
	}
	start := time.Now()
	if err := p.wait(context.Background(), 1); err != nil || time.Since(start) < 900*time.Millisecond {
		t.Fatal("one-byte limit ignored", err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if err := p.wait(ctx, 1); err == nil {
		t.Fatal("cancelled limit wait succeeded")
	}
}

func TestExplicitHTTPProtocols(t *testing.T) {
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { _, _ = io.WriteString(w, r.Proto) })
	server := httptest.NewUnstartedServer(handler)
	server.EnableHTTP2 = true
	server.StartTLS()
	defer server.Close()
	certs := x509.NewCertPool()
	certs.AddCert(server.Certificate())
	cfg := &tls.Config{RootCAs: certs}
	check := func(raw, protocol, want string) {
		t.Helper()
		req, err := http.NewRequestWithContext(t.Context(), "GET", raw, nil)
		if err != nil {
			t.Fatal(err)
		}
		conn, closeConn, err := connect(t.Context(), req.URL, protocol, cfg)
		if err != nil {
			t.Fatal(err)
		}
		defer closeConn()
		rsp, err := conn.RoundTrip(req)
		if err != nil {
			t.Fatal(err)
		}
		defer rsp.Body.Close()
		b, err := io.ReadAll(rsp.Body)
		if err != nil || rsp.Proto != want || string(b) != want {
			t.Fatal(rsp.Proto, string(b), want, err)
		}
	}
	check(server.URL, "http1", "HTTP/1.1")
	check(server.URL, "http2", "HTTP/2.0")
	check(server.URL, "auto", "HTTP/2.0")
	h2c := httptest.NewUnstartedServer(handler)
	h2c.Config.Protocols = new(http.Protocols)
	h2c.Config.Protocols.SetUnencryptedHTTP2(true)
	h2c.Start()
	defer h2c.Close()
	check(h2c.URL, "h2c", "HTTP/2.0")
	udp, err := net.ListenPacket("udp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer udp.Close()
	h3 := &http3.Server{Handler: handler, TLSConfig: &tls.Config{Certificates: server.TLS.Certificates}}
	done := make(chan error, 1)
	go func() { done <- h3.Serve(udp) }()
	defer func() { _ = h3.Close(); <-done }()
	check("https://"+udp.LocalAddr().String(), "http3", "HTTP/3.0")
}
