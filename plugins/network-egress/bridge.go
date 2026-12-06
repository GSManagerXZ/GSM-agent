package main

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"sync"
	"sync/atomic"
)

type worker struct {
	ctx     context.Context
	cancel  context.CancelFunc
	out     io.Writer
	writeMu sync.Mutex
	mu      sync.Mutex
	streams map[uint64]*stream
}

type inbound struct {
	kind  string
	data  []byte
	value json.RawMessage
}

type stream struct {
	w                *worker
	id               uint64
	ctx              context.Context
	cancel           context.CancelFunc
	in               chan inbound
	credits          chan struct{}
	outstanding      atomic.Int32
	inputOutstanding atomic.Int32
	peerClosed       atomic.Bool
	broken           atomic.Pointer[failure]
	inputEOF         bool // 只由 IPC 接收循环访问。
}

func runWorker(r io.Reader, out io.Writer) error {
	hello, err := readFrame(r)
	if err != nil {
		return err
	}
	if hello.Type != "hello" || hello.IPCMajor != 1 || hello.BridgeProtocol != 1 {
		return errWire
	}
	if err := writeFrame(out, ready); err != nil {
		return err
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	w := &worker{ctx: ctx, cancel: cancel, out: out, streams: make(map[uint64]*stream)}
	readDone := make(chan error, 1)
	go func() { readDone <- w.readLoop(r) }()
	select {
	case <-ctx.Done():
		return errWire
	case err := <-readDone:
		return err
	}
}

func (w *worker) readLoop(r io.Reader) error {
	for {
		f, err := readFrame(r)
		if errors.Is(err, io.EOF) {
			return nil
		}
		if err != nil {
			return err
		}
		switch f.Type {
		case "shutdown":
			return nil
		case "bridgeIncoming":
			if err := w.start(f); err != nil {
				return err
			}
		case "bridgePacket":
			if f.Side != "provider" || f.Packet == nil {
				return errWire
			}
			w.mu.Lock()
			s := w.streams[f.StreamID]
			w.mu.Unlock()
			// 正常结束后仍可能到达对端的最后一个信用或取消。
			if s != nil {
				s.accept(*f.Packet)
			}
		default:
			return errWire
		}
	}
}

func (w *worker) start(f frame) error {
	w.mu.Lock()
	if _, exists := w.streams[f.StreamID]; exists {
		w.mu.Unlock()
		return errWire
	}
	if len(w.streams) == maxStreams {
		w.mu.Unlock()
		return w.send(f.StreamID, packet{Kind: "close", Error: fault("resourceExhausted", "并发流已达上限")})
	}
	ctx, cancel := context.WithCancel(w.ctx)
	s := &stream{w: w, id: f.StreamID, ctx: ctx, cancel: cancel, in: make(chan inbound, window+1), credits: make(chan struct{}, window)}
	for i := 0; i < window; i++ {
		s.credits <- struct{}{}
	}
	w.streams[s.id] = s
	w.mu.Unlock()
	go func() {
		result := runOperation(s, f.Operation, f.Params)
		cancel()
		if protocolError := s.broken.Load(); protocolError != nil {
			result = protocolError
		}
		if !s.peerClosed.Load() && w.ctx.Err() == nil {
			if result == nil {
				_ = w.send(s.id, packet{Kind: "eof"})
			}
			_ = w.send(s.id, packet{Kind: "close", Error: result})
		}
		w.mu.Lock()
		delete(w.streams, s.id)
		w.mu.Unlock()
	}()
	return nil
}

func (w *worker) send(id uint64, p packet) error {
	return w.sendWith(w.ctx, id, p)
}

func (w *worker) sendWith(ctx context.Context, id uint64, p packet) error {
	w.writeMu.Lock()
	defer w.writeMu.Unlock()
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := writeFrame(w.out, frame{Type: "bridgePacket", StreamID: id, Side: "provider", Packet: &p}); err != nil {
		w.cancel()
		return err
	}
	return nil
}

func (s *stream) reject() {
	s.broken.CompareAndSwap(nil, fault("invalidArgument", "流消息违反协议"))
	s.cancel()
}

func (s *stream) accept(p packet) {
	if s.ctx.Err() != nil {
		return
	}
	switch p.Kind {
	case "close":
		s.peerClosed.Store(true)
		s.cancel()
	case "credit":
		if n := s.outstanding.Add(-1); n < 0 {
			s.reject()
			return
		}
		select {
		case s.credits <- struct{}{}:
		default:
			s.reject()
		}
	case "eof", "data", "event":
		if s.inputEOF {
			s.reject()
			return
		}
		item := inbound{kind: p.Kind}
		if p.Kind == "eof" {
			s.inputEOF = true
		} else {
			if s.inputOutstanding.Add(1) > window {
				s.reject()
				return
			}
			if p.Kind == "data" {
				b, ok := decodeData(p.Data)
				if !ok {
					s.reject()
					return
				}
				item.data = b
			} else {
				if len(p.Value) == 0 || p.Value[0] != '{' {
					s.reject()
					return
				}
				item.value = p.Value
			}
		}
		select {
		case s.in <- item:
		default:
			s.reject()
		}
	default:
		s.reject()
	}
}

func (s *stream) next(ctx context.Context) (inbound, error) {
	select {
	case <-ctx.Done():
		return inbound{}, ctx.Err()
	case p := <-s.in:
		return p, ctx.Err()
	}
}

func (s *stream) consumed(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	s.inputOutstanding.Add(-1)
	return s.w.sendWith(ctx, s.id, packet{Kind: "credit"})
}

func (s *stream) emit(ctx context.Context, p packet) error {
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-s.credits:
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	s.outstanding.Add(1)
	return s.w.sendWith(ctx, s.id, p)
}

func (s *stream) event(ctx context.Context, event any) error {
	b, err := json.Marshal(event)
	if err != nil {
		return err
	}
	if len(b) > maxFrame-256 {
		return errWire
	}
	return s.emit(ctx, packet{Kind: "event", Value: b})
}

func (s *stream) data(ctx context.Context, b []byte) error {
	return s.emit(ctx, packet{Kind: "data", Data: base64.StdEncoding.EncodeToString(b)})
}
