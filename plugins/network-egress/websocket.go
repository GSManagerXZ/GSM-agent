package main

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"unicode/utf8"

	"github.com/coder/websocket"
)

type wsReadyEvent struct {
	Type        string `json:"type"`
	Subprotocol string `json:"subprotocol"`
}

type wsMessageEvent struct {
	Type        string  `json:"type"`
	MessageType string  `json:"messageType"`
	Size        *uint64 `json:"size"`
}

type wsCloseEvent struct {
	Type   string `json:"type"`
	Code   uint16 `json:"code"`
	Reason string `json:"reason"`
}

type wsResult struct {
	close     *wsCloseEvent
	bad       *failure
	err       error
	uncertain bool
}

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func runWebSocket(ctx context.Context, s *stream, p parameters, cfg *tls.Config) *failure {
	t := tcpTransport("http1", cfg)
	defer t.CloseIdleConnections()
	// 握手后库会接管并清空 resp.Body；保留底层关闭入口用于取消正在等待的关闭握手。
	var upgraded io.Closer
	transport := roundTripFunc(func(r *http.Request) (*http.Response, error) {
		resp, err := t.RoundTrip(r)
		if err == nil && resp.StatusCode == http.StatusSwitchingProtocols {
			upgraded = resp.Body
		}
		return resp, err
	})
	client := &http.Client{Transport: transport, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}
	c, resp, err := websocket.Dial(ctx, p.target.String(), &websocket.DialOptions{HTTPClient: client, HTTPHeader: requestFields(p), Subprotocols: p.Subprotocols})
	if c != nil {
		stop := context.AfterFunc(ctx, func() { _ = upgraded.Close() })
		defer stop()
		defer c.CloseNow()
	}
	if resp != nil {
		if e := s.event(ctx, responseHeaders(resp)); e != nil {
			return transportFailure(ctx, e, false)
		}
	}
	if err != nil {
		if resp != nil {
			_ = resp.Body.Close()
			return fault("remoteRejected", "远端未接受有效的 WebSocket 握手")
		}
		return transportFailure(ctx, err, false)
	}
	if err := s.event(ctx, wsReadyEvent{"wsReady", c.Subprotocol()}); err != nil {
		return transportFailure(ctx, err, false)
	}
	c.SetReadLimit(maxWS + 1)
	ioCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	readDone := make(chan wsResult, 1)
	writeDone := make(chan wsResult, 1)
	go func() { readDone <- readWS(ioCtx, s, c) }()
	go func() { writeDone <- writeWS(ioCtx, s, c) }()
	var result wsResult
	select {
	case result = <-readDone:
		cancel()
		_ = upgraded.Close()
		<-writeDone
	case result = <-writeDone:
		// 等待读者退出，防止终态之后再发送消息数据。
		cancel()
		read := <-readDone
		if read.close != nil {
			result = read
		}
	}
	if result.bad != nil {
		return result.bad
	}
	if result.close != nil {
		if err := s.event(ctx, *result.close); err != nil {
			return transportFailure(ctx, err, false)
		}
		return nil
	}
	if result.err != nil {
		return transportFailure(ctx, result.err, result.uncertain)
	}
	return nil
}

func socketResult(err error, uncertain bool) wsResult {
	var close websocket.CloseError
	if errors.As(err, &close) {
		return wsResult{close: &wsCloseEvent{"wsClose", uint16(close.Code), close.Reason}}
	}
	return wsResult{err: err, uncertain: uncertain}
}

func readWS(ctx context.Context, s *stream, c *websocket.Conn) wsResult {
	for {
		typ, r, err := c.Reader(ctx)
		if err != nil {
			return socketResult(err, false)
		}
		// RFC6455 分片不提供消息总长度；最多缓存一条 1 MiB 消息以先发元数据。
		payload, err := io.ReadAll(io.LimitReader(r, maxWS+1))
		if len(payload) > maxWS {
			return wsResult{bad: fault("resourceExhausted", "WebSocket 消息超过 1 MiB")}
		}
		if err != nil {
			return socketResult(err, false)
		}
		kind := "binary"
		if typ == websocket.MessageText {
			kind = "text"
			if !utf8.Valid(payload) {
				return wsResult{bad: fault("remoteRejected", "远端 WebSocket 文本不是有效 UTF-8")}
			}
		}
		n := uint64(len(payload))
		if err := s.event(ctx, wsMessageEvent{"wsMessage", kind, &n}); err != nil {
			return wsResult{err: err}
		}
		for len(payload) > 0 {
			n := min(maxData, len(payload))
			if err := s.data(ctx, payload[:n]); err != nil {
				return wsResult{err: err}
			}
			payload = payload[n:]
		}
	}
}

func validCloseCode(code uint16) bool {
	if code >= 3000 && code <= 4999 {
		return true
	}
	switch code {
	case 1000, 1001, 1002, 1003, 1007, 1008, 1009, 1010, 1011, 1012, 1013, 1014:
		return true
	default:
		return false
	}
}

func writeWS(ctx context.Context, s *stream, c *websocket.Conn) wsResult {
	for {
		p, err := s.next(ctx)
		if err != nil {
			return wsResult{err: err}
		}
		if p.kind == "eof" {
			if err := c.Close(websocket.StatusNormalClosure, ""); err != nil {
				return socketResult(err, false)
			}
			return wsResult{close: &wsCloseEvent{"wsClose", 1000, ""}}
		}
		var kind struct {
			Type string `json:"type"`
		}
		if p.kind != "event" || json.Unmarshal(p.value, &kind) != nil {
			return wsResult{bad: invalid("WebSocket 数据前缺少消息事件")}
		}
		switch kind.Type {
		case "wsClose":
			var close wsCloseEvent
			if json.Unmarshal(p.value, &close) != nil || !validCloseCode(close.Code) || len(close.Reason) > 123 || !utf8.ValidString(close.Reason) {
				return wsResult{bad: invalid("WebSocket 关闭码或原因无效")}
			}
			if err := s.consumed(ctx); err != nil {
				return wsResult{err: err}
			}
			if err := c.Close(websocket.StatusCode(close.Code), close.Reason); err != nil {
				return socketResult(err, false)
			}
			return wsResult{close: &close}
		case "wsMessage":
			var msg wsMessageEvent
			if json.Unmarshal(p.value, &msg) != nil || msg.Size == nil || (msg.MessageType != "text" && msg.MessageType != "binary") {
				return wsResult{bad: invalid("WebSocket 消息类型或长度无效")}
			}
			if *msg.Size > maxWS {
				return wsResult{bad: fault("resourceExhausted", "WebSocket 消息超过 1 MiB")}
			}
			if err := s.consumed(ctx); err != nil {
				return wsResult{err: err}
			}
			payload := make([]byte, int(*msg.Size))
			for offset := 0; offset < len(payload); {
				p, err := s.next(ctx)
				if err != nil {
					return wsResult{err: err}
				}
				if p.kind != "data" || len(p.data) > len(payload)-offset {
					return wsResult{bad: invalid("WebSocket 消息内容与声明长度不一致")}
				}
				offset += copy(payload[offset:], p.data)
				if err := s.consumed(ctx); err != nil {
					return wsResult{err: err}
				}
			}
			typ := websocket.MessageBinary
			if msg.MessageType == "text" {
				typ = websocket.MessageText
				if !utf8.Valid(payload) {
					return wsResult{bad: invalid("WebSocket 文本不是有效 UTF-8")}
				}
			}
			if err := c.Write(ctx, typ, payload); err != nil {
				return socketResult(err, true)
			}
		default:
			return wsResult{bad: invalid("不支持此 WebSocket 事件")}
		}
	}
}
