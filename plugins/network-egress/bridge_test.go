package main

import (
	"bytes"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"io"
	"testing"
	"time"
)

func TestWire(t *testing.T) {
	var b bytes.Buffer
	f := frame{Type: "bridgePacket", StreamID: ^uint64(0), Side: "provider", Packet: &packet{Kind: "data", Data: "YQ=="}}
	if err := writeFrame(&b, f); err != nil {
		t.Fatal(err)
	}
	if int(binary.BigEndian.Uint32(b.Bytes())) != b.Len()-4 {
		t.Fatal("bad frame length")
	}
	got, err := readFrame(&b)
	if err != nil || got.StreamID != f.StreamID || got.Packet.Data != "YQ==" {
		t.Fatal(got, err)
	}
	for _, data := range []string{"YQ", "YR==", "YQ==\n", "", base64.StdEncoding.EncodeToString(make([]byte, maxData+1))} {
		if _, ok := decodeData(data); ok {
			t.Fatal("accepted malformed or oversized data")
		}
	}
	if b, ok := decodeData(base64.StdEncoding.EncodeToString(make([]byte, maxData))); !ok || len(b) != maxData {
		t.Fatal("did not accept full packet")
	}
	var length [4]byte
	binary.BigEndian.PutUint32(length[:], maxFrame+1)
	if _, err := readFrame(bytes.NewReader(length[:])); err != errWire {
		t.Fatal(err)
	}
}

type harness struct {
	t    *testing.T
	in   *io.PipeWriter
	out  chan frame
	done chan error
}

func newHarness(t *testing.T) *harness {
	r, w := io.Pipe()
	outR, outW := io.Pipe()
	h := &harness{t, w, make(chan frame, 32), make(chan error, 1)}
	go func() { h.done <- runWorker(r, outW); outW.Close() }()
	go func() {
		defer close(h.out)
		for {
			f, err := readFrame(outR)
			if err != nil {
				return
			}
			h.out <- f
		}
	}()
	t.Cleanup(func() {
		w.Close()
		outR.Close()
		select {
		case err := <-h.done:
			if err != nil {
				t.Error(err)
			}
		case <-time.After(3 * time.Second):
			t.Error("worker did not exit")
		}
	})
	h.send(frame{Type: "hello", IPCMajor: 1, BridgeProtocol: 1})
	if f := h.read(); f.Type != "ready" || f.IPCMajor != 1 || f.BridgeProtocol != 1 {
		t.Fatalf("bad ready: %+v", f)
	}
	return h
}

func (h *harness) send(v any) {
	h.t.Helper()
	if err := writeFrame(h.in, v); err != nil {
		h.t.Fatal(err)
	}
}
func (h *harness) open(id uint64, op string, params map[string]any) {
	h.t.Helper()
	p, err := json.Marshal(params)
	if err != nil {
		h.t.Fatal(err)
	}
	h.send(frame{Type: "bridgeIncoming", StreamID: id, Operation: op, Params: p})
}
func (h *harness) sendPacket(id uint64, p packet) {
	h.send(frame{Type: "bridgePacket", StreamID: id, Side: "provider", Packet: &p})
}
func (h *harness) sendData(id uint64, b []byte) {
	h.sendPacket(id, packet{Kind: "data", Data: base64.StdEncoding.EncodeToString(b)})
}
func (h *harness) sendEvent(id uint64, e any) {
	b, _ := json.Marshal(e)
	h.sendPacket(id, packet{Kind: "event", Value: b})
}
func (h *harness) read() frame {
	h.t.Helper()
	select {
	case f, ok := <-h.out:
		if ok {
			return f
		}
		h.t.Fatal("early IPC EOF")
	case <-time.After(5 * time.Second):
		h.t.Fatal("IPC read timed out")
	}
	return frame{}
}
func (h *harness) next() frame {
	f := h.read()
	if f.Packet == nil || f.Side != "provider" {
		h.t.Fatal("bad packet envelope")
	}
	if f.Packet.Kind == "event" || f.Packet.Kind == "data" {
		h.sendPacket(f.StreamID, packet{Kind: "credit"})
	}
	return f
}

type transcript struct {
	events  []json.RawMessage
	data    []byte
	failure *failure
	eof     bool
}

func (h *harness) collect(id uint64) transcript {
	h.t.Helper()
	var result transcript
	for {
		f := h.next()
		if f.StreamID != id {
			h.t.Fatal("unexpected stream ID")
		}
		p := f.Packet
		switch p.Kind {
		case "event":
			result.events = append(result.events, p.Value)
		case "data":
			b, ok := decodeData(p.Data)
			if !ok {
				h.t.Fatal("invalid worker data")
			}
			result.data = append(result.data, b...)
		case "eof":
			result.eof = true
		case "close":
			result.failure = p.Error
			return result
		}
	}
}
func eventType(raw json.RawMessage) string {
	var e struct{ Type string }
	_ = json.Unmarshal(raw, &e)
	return e.Type
}

func TestInputWindowAndConcurrency(t *testing.T) {
	h := newHarness(t)
	for i := uint64(1); i <= maxStreams+1; i++ {
		h.open(i, "request", map[string]any{"url": "http://127.0.0.1:1", "userAgent": "fixture", "method": "POST", "hasBody": true, "contentLength": 0})
	}
	f := h.next()
	if f.StreamID != maxStreams+1 || f.Packet.Error == nil || f.Packet.Error.Code != "resourceExhausted" {
		t.Fatalf("expected stream limit: %+v", f)
	}
	// 已知零长度正文必须先读 EOF；若发送正文则在派发前拒绝。
	h.sendData(1, []byte("x"))
	result := h.collect(1)
	if result.failure == nil || result.failure.Code != "invalidArgument" {
		t.Fatal(result.failure)
	}
	for id := uint64(2); id <= maxStreams; id++ {
		h.sendPacket(id, packet{Kind: "close"})
	}
}

func TestWorkerRejectsBadHandshake(t *testing.T) {
	var in, out bytes.Buffer
	_ = writeFrame(&in, frame{Type: "hello", IPCMajor: 1, BridgeProtocol: 2})
	if err := runWorker(&in, &out); err != errWire || out.Len() != 0 {
		t.Fatal(err, out.Len())
	}
}
