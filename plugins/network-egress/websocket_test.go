package main

import (
	"bytes"
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
)

func TestWebSocketHandshakeFramesAndClose(t *testing.T) {
	data := bytes.Repeat([]byte{0xB7}, maxData+15)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, &websocket.AcceptOptions{Subprotocols: []string{"echo.v1"}})
		if err != nil {
			t.Error(err)
			return
		}
		defer c.CloseNow()
		c.SetReadLimit(maxWS)
		kind, d, err := c.Read(r.Context())
		if err != nil || kind != websocket.MessageBinary || !bytes.Equal(d, data) {
			t.Error("unexpected inbound WS message", err)
			return
		}
		if err = c.Write(r.Context(), kind, d); err != nil {
			t.Error(err)
			return
		}
		_, _, err = c.Read(r.Context())
		if websocket.CloseStatus(err) != 4001 {
			t.Error("missing requested close", err)
		}
	}))
	defer srv.Close()
	h := newHarness(t)
	h.open(1, "websocket", map[string]any{"url": "ws" + strings.TrimPrefix(srv.URL, "http"), "userAgent": "fixture", "subprotocols": []string{"echo.v1"}, "timeoutMs": 3000})
	var headers headersEvent
	f := h.next()
	if json.Unmarshal(f.Packet.Value, &headers) != nil || headers.Status != 101 || headers.Protocol != "HTTP/1.1" {
		t.Fatal(headers)
	}
	var agreed wsReadyEvent
	f = h.next()
	if json.Unmarshal(f.Packet.Value, &agreed) != nil || agreed.Type != "wsReady" || agreed.Subprotocol != "echo.v1" {
		t.Fatal(agreed)
	}
	n := uint64(len(data))
	h.sendEvent(1, wsMessageEvent{"wsMessage", "binary", &n})
	h.sendData(1, data[:maxData])
	h.sendData(1, data[maxData:])
	var got []byte
	var sawMeta bool
	for len(got) < len(data) {
		f = h.next()
		switch f.Packet.Kind {
		case "credit":
		case "event":
			var e wsMessageEvent
			if json.Unmarshal(f.Packet.Value, &e) != nil || e.Type != "wsMessage" || e.MessageType != "binary" || e.Size == nil || *e.Size != n {
				t.Fatal(e)
			}
			sawMeta = true
		case "data":
			seg, ok := decodeData(f.Packet.Data)
			if !ok || !sawMeta {
				t.Fatal("message data preceded metadata")
			}
			got = append(got, seg...)
		default:
			t.Fatal(f.Packet)
		}
	}
	if !bytes.Equal(got, data) {
		t.Fatal("WS body changed")
	}
	h.sendEvent(1, wsCloseEvent{"wsClose", 4001, "done"})
	tr := h.collect(1)
	var closed wsCloseEvent
	if tr.failure != nil || !tr.eof || len(tr.events) != 1 || json.Unmarshal(tr.events[0], &closed) != nil || closed.Code != 4001 || closed.Type != "wsClose" {
		t.Fatalf("invalid close: %+v %+v", tr, closed)
	}
}

func testStream(t *testing.T, out io.Writer) (*stream, context.Context) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	t.Cleanup(cancel)
	w := &worker{ctx: ctx, cancel: cancel, out: out}
	s := &stream{w: w, id: 1, ctx: ctx, cancel: cancel, in: make(chan inbound, window+1), credits: make(chan struct{}, window)}
	for i := 0; i < window; i++ {
		s.credits <- struct{}{}
	}
	return s, ctx
}

func TestWSSWithVerifiedCertificate(t *testing.T) {
	srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			t.Error(err)
			return
		}
		defer c.CloseNow()
		_ = c.Close(4000, "server closed")
	}))
	defer srv.Close()
	root := x509.NewCertPool()
	root.AddCert(srv.Certificate())
	b, _ := json.Marshal(map[string]any{"url": "wss" + strings.TrimPrefix(srv.URL, "https"), "userAgent": "fixture"})
	p, bad := parseParameters("websocket", b)
	if bad != nil {
		t.Fatal(bad)
	}
	var out bytes.Buffer
	s, ctx := testStream(t, &out)
	if fail := runWebSocket(ctx, s, p, &tls.Config{RootCAs: root}); fail != nil {
		t.Fatal(fail)
	}
	for _, want := range []string{"headers", "wsReady", "wsClose"} {
		f, err := readFrame(&out)
		if err != nil || eventType(f.Packet.Value) != want {
			t.Fatal(want, f, err)
		}
	}
}
