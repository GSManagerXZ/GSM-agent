package main

import (
	"bytes"
	"context"
	"errors"
	"io"
	"math"
	"mime"
	"mime/multipart"
	"net/textproto"
	"sync"
	"sync/atomic"
	"time"

	"golang.org/x/time/rate"
)

var errBody = errors.New("invalid streamed body")

type pacing struct {
	limit *rate.Limiter
	chunk int
}

func newPacing(bps *uint64) pacing {
	if bps == nil {
		return pacing{chunk: maxData}
	}
	// 低速使用 1 字节突发；高速也最多预留约 100ms，不赠送初始额度。
	burst := int(min(uint64(maxData), max(uint64(1), *bps/10)))
	lim := rate.NewLimiter(rate.Limit(*bps), burst)
	lim.AllowN(time.Now(), burst)
	return pacing{lim, burst}
}

func (p pacing) wait(ctx context.Context, n int) error {
	if p.limit != nil {
		return p.limit.WaitN(ctx, n)
	}
	return ctx.Err()
}

type progressEvent struct {
	Type             string  `json:"type"`
	Phase            string  `json:"phase"`
	BytesTransferred uint64  `json:"bytesTransferred"`
	TotalBytes       *uint64 `json:"totalBytes,omitempty"`
	BytesPerSecond   uint64  `json:"bytesPerSecond"`
}

const progressInterval = 250 * time.Millisecond

type meter struct {
	mu           sync.Mutex
	phase        string
	total        *uint64
	bytes        uint64
	windowStart  time.Time
	windowBytes  uint64
	lastEmission time.Time
	lastRate     uint64
	sampled      bool
}

func newMeter(phase string, total *uint64) *meter {
	now := time.Now()
	return &meter{phase: phase, total: total, windowStart: now, lastEmission: now}
}

func (m *meter) eventAt(kind string, now time.Time) progressEvent {
	duration := now.Sub(m.windowStart)
	actual := m.lastRate
	if duration > 0 && (!m.sampled || duration >= progressInterval) {
		actual = uint64(min(float64(m.bytes-m.windowBytes)/duration.Seconds(), float64(math.MaxInt64)))
	}
	return progressEvent{kind, m.phase, m.bytes, m.total, actual}
}

func (m *meter) snapshot(kind string) progressEvent {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.eventAt(kind, time.Now())
}

func (m *meter) advance(ctx context.Context, s *stream, n int) error {
	m.mu.Lock()
	m.bytes += uint64(n)
	now := time.Now()
	if now.Sub(m.lastEmission) < progressInterval {
		m.mu.Unlock()
		return nil
	}
	event := m.eventAt("progress", now)
	m.windowStart, m.windowBytes, m.lastRate, m.sampled = now, m.bytes, event.BytesPerSecond, true
	m.mu.Unlock()
	if err := s.event(ctx, event); err != nil {
		return err
	}
	m.mu.Lock()
	m.lastEmission = time.Now()
	m.mu.Unlock()
	return nil
}

type streamBody struct {
	ctx      context.Context
	cancel   context.CancelFunc
	s        *stream
	current  []byte
	length   *uint64
	read     uint64
	eof      bool
	complete atomic.Bool
	fault    atomic.Bool
	pace     pacing
	meter    *meter
}

func (b *streamBody) Close() error { b.cancel(); return nil }

func (b *streamBody) invalid() error {
	b.fault.Store(true)
	return errBody
}

func (b *streamBody) expectEOF() error {
	f, err := b.s.next(b.ctx)
	if err != nil {
		return err
	}
	if f.kind != "eof" {
		return b.invalid()
	}
	b.eof = true
	return nil
}

func (b *streamBody) Read(p []byte) (int, error) {
	if b.complete.Load() {
		return 0, io.EOF
	}
	if len(p) == 0 {
		return 0, nil
	}
	if !b.eof && len(b.current) == 0 {
		f, err := b.s.next(b.ctx)
		if err != nil {
			return 0, err
		}
		switch f.kind {
		case "eof":
			b.eof = true
		case "data":
			if b.length != nil && uint64(len(f.data)) > *b.length-b.read {
				return 0, b.invalid()
			}
			b.current = f.data
		default:
			return 0, b.invalid()
		}
	}
	if b.eof {
		if b.length != nil && b.read != *b.length {
			return 0, b.invalid()
		}
		b.complete.Store(true)
		return 0, io.EOF
	}
	n := min(len(p), len(b.current), b.pace.chunk)
	if err := b.pace.wait(b.ctx, n); err != nil {
		return 0, err
	}
	copy(p, b.current[:n])
	b.current = b.current[n:]
	if len(b.current) == 0 {
		if err := b.s.consumed(b.ctx); err != nil {
			return 0, err
		}
	}
	b.read += uint64(n)
	// 不将已声明长度的最后一段交给 HTTP 传输，直到调用方确认结束。
	if b.length != nil && b.read == *b.length {
		if err := b.expectEOF(); err != nil {
			return 0, err
		}
	}
	if b.meter != nil {
		if err := b.meter.advance(b.ctx, b.s, n); err != nil {
			return 0, err
		}
	}
	if b.eof {
		b.complete.Store(true)
	}
	return n, nil
}

type multipartBody struct {
	io.Reader
	io.Closer
	suffix *bytes.Reader
}

func wrapMultipart(body *streamBody, m *formPart) (*multipartBody, string, int64, error) {
	var temp bytes.Buffer
	w := multipart.NewWriter(&temp)
	h := make(textproto.MIMEHeader)
	h.Set("Content-Disposition", mime.FormatMediaType("form-data", map[string]string{"name": m.FieldName, "filename": m.FileName}))
	contentType := m.ContentType
	if contentType == "" {
		contentType = "application/octet-stream"
	}
	h.Set("Content-Type", contentType)
	if _, err := w.CreatePart(h); err != nil {
		return nil, "", 0, err
	}
	prefix := bytes.Clone(temp.Bytes())
	temp.Reset()
	if err := w.Close(); err != nil {
		return nil, "", 0, err
	}
	suffix := bytes.NewReader(temp.Bytes())
	var length int64 = -1
	if body.length != nil {
		overhead := uint64(len(prefix) + suffix.Len())
		if *body.length > math.MaxInt64-overhead {
			return nil, "", 0, errBody
		}
		length = int64(*body.length + overhead)
	}
	return &multipartBody{io.MultiReader(bytes.NewReader(prefix), body, suffix), body, suffix}, w.FormDataContentType(), length, nil
}
