package main

import (
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
)

func TestOrdinaryRequestFullDuplex(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ctrl := http.NewResponseController(w)
		if err := ctrl.EnableFullDuplex(); err != nil {
			t.Error(err)
			return
		}
		_, _ = io.WriteString(w, "ready")
		if err := ctrl.Flush(); err != nil {
			t.Error(err)
			return
		}
		b, err := io.ReadAll(r.Body)
		if err != nil || string(b) != "complete" {
			t.Error("full-duplex upload did not finish", err)
			return
		}
		_, _ = io.WriteString(w, " done")
	}))
	defer srv.Close()
	h := newHarness(t)
	h.open(1, "request", map[string]any{"url": srv.URL, "userAgent": "fixture", "method": "POST", "hasBody": true, "contentLength": 8, "timeoutMs": 3000})
	f := h.next()
	if eventType(f.Packet.Value) != "headers" {
		t.Fatal(f)
	}
	f = h.next()
	b, _ := decodeData(f.Packet.Data)
	if string(b) != "ready" {
		t.Fatal("response did not begin before body")
	}
	h.sendData(1, []byte("complete"))
	h.sendPacket(1, packet{Kind: "eof"})
	tr := h.collect(1)
	if tr.failure != nil || !tr.eof || string(tr.data) != " done" {
		t.Fatalf("bad duplex result: %+v", tr)
	}
}

func TestUnconfirmedWriteIsNotReplayed(t *testing.T) {
	var requests atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests.Add(1)
		b, err := io.ReadAll(r.Body)
		if err != nil || string(b) != "side effect" {
			t.Error("fixture did not receive request", err)
		}
		conn, _, err := http.NewResponseController(w).Hijack()
		if err != nil {
			t.Error(err)
			return
		}
		_ = conn.Close()
	}))
	defer srv.Close()
	h := newHarness(t)
	h.open(1, "request", map[string]any{"url": srv.URL + "?private=fixture-secret", "userAgent": "fixture", "method": "POST", "hasBody": true, "contentLength": 11, "headers": []field{{"Idempotency-Key", "fixture-key"}}, "timeoutMs": 3000})
	h.sendData(1, []byte("side effect"))
	h.sendPacket(1, packet{Kind: "eof"})
	tr := h.collect(1)
	if tr.failure == nil || tr.failure.Code != "outcomeUnknown" || tr.eof || requests.Load() != 1 {
		t.Fatalf("unexpected handling of unconfirmed write: %+v requests=%d", tr, requests.Load())
	}
}
