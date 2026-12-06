package main

import (
	"bytes"
	"crypto/tls"
	"crypto/x509"
	"encoding/base64"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/quic-go/quic-go/http3"
)

func TestStreamedUploadProtocols(t *testing.T) {
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		b, err := io.ReadAll(r.Body)
		if err != nil || string(b) != "fixed body" {
			t.Error("upload not received", err)
			w.WriteHeader(400)
			return
		}
		w.WriteHeader(201)
	})
	tlsServer := httptest.NewUnstartedServer(handler)
	tlsServer.EnableHTTP2 = true
	tlsServer.StartTLS()
	defer tlsServer.Close()
	roots := x509.NewCertPool()
	roots.AddCert(tlsServer.Certificate())
	cfg := &tls.Config{RootCAs: roots}
	udp, err := net.ListenPacket("udp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer udp.Close()
	h3 := &http3.Server{Handler: handler, TLSConfig: &tls.Config{Certificates: tlsServer.TLS.Certificates}}
	done := make(chan error, 1)
	go func() { done <- h3.Serve(udp) }()
	defer func() { _ = h3.Close(); <-done }()
	for _, tc := range []struct{ protocol, url string }{{"http2", tlsServer.URL}, {"http3", "https://" + udp.LocalAddr().String()}} {
		t.Run(tc.protocol, func(t *testing.T) {
			raw, _ := json.Marshal(map[string]any{"url": tc.url, "userAgent": "fixture", "protocol": tc.protocol, "contentLength": 10})
			p, bad := parseParameters("upload", raw)
			if bad != nil {
				t.Fatal(bad)
			}
			var out bytes.Buffer
			s, ctx := testStream(t, &out)
			s.accept(packet{Kind: "data", Data: base64.StdEncoding.EncodeToString([]byte("fixed body"))})
			s.accept(packet{Kind: "eof"})
			if fail := runHTTP(ctx, s, "upload", p, cfg); fail != nil {
				t.Fatal(fail)
			}
			found := false
			for out.Len() > 0 {
				f, err := readFrame(&out)
				if err != nil {
					t.Fatal(err)
				}
				if eventType(f.Packet.Value) == "transferComplete" {
					found = true
				}
			}
			if !found {
				t.Fatal("no confirmed transfer completion")
			}
		})
	}
}

func TestRecentRateWindow(t *testing.T) {
	start := time.Now()
	m := meter{phase: "uploading", windowStart: start, bytes: 100}
	if e := m.eventAt("progress", start.Add(time.Second)); e.BytesPerSecond != 100 {
		t.Fatal(e)
	}
	m.windowStart, m.windowBytes, m.sampled, m.lastRate = start.Add(time.Second), 100, true, 100
	m.bytes = 300
	if e := m.eventAt("progress", start.Add(1500*time.Millisecond)); e.BytesPerSecond != 400 {
		t.Fatal(e)
	}
	if e := m.eventAt("transferComplete", start.Add(1100*time.Millisecond)); e.BytesPerSecond != 100 || e.BytesTransferred != 300 {
		t.Fatal(e)
	}
}
