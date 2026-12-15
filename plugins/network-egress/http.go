package main

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptrace"
	"net/netip"
	"net/url"
	"sort"
	"strings"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/quic-go/quic-go"
	"github.com/quic-go/quic-go/http3"
	"golang.org/x/net/idna"
)

const headerBudget = 256 << 10

var errALPN = errors.New("requested protocol not negotiated")

var errLocal = errors.New("公网下载不能连接本机、内网或特殊用途地址")

// 每次拨号（含重定向、双栈回退）核对系统最终选择的数字地址，不预查后再解析。
func publicSocket(_, address string, _ syscall.RawConn) error {
	ap, err := netip.ParseAddrPort(address)
	if err != nil {
		return errLocal
	}
	ip := ap.Addr().Unmap()
	if ip.Zone() != "" || !ip.IsGlobalUnicast() || ip.IsPrivate() {
		return errLocal
	}
	if ip.Is6() && !netip.MustParsePrefix("2000::/3").Contains(ip) {
		return errLocal
	}
	for _, reserved := range []string{"0.0.0.0/8", "100.64.0.0/10", "192.0.0.0/24", "192.0.2.0/24", "192.88.99.0/24", "198.18.0.0/15", "198.51.100.0/24", "203.0.113.0/24", "240.0.0.0/4", "2001::/23", "2001:db8::/32", "2002::/16", "3fff::/20"} {
		if netip.MustParsePrefix(reserved).Contains(ip) {
			return errLocal
		}
	}
	return nil
}

type headersEvent struct {
	Type          string  `json:"type"`
	Status        int     `json:"status"`
	Protocol      string  `json:"protocol"`
	Headers       []field `json:"headers"`
	ContentLength *uint64 `json:"contentLength,omitempty"`
}

type trailersEvent struct {
	Type    string  `json:"type"`
	Headers []field `json:"headers"`
}

func runOperation(s *stream, operation string, raw json.RawMessage) *failure {
	p, bad := parseParameters(operation, raw)
	if bad != nil {
		return bad
	}
	ctx := s.ctx
	if p.TimeoutMS != nil {
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, time.Duration(*p.TimeoutMS)*time.Millisecond)
		defer cancel()
	}
	if operation == "websocket" {
		return runWebSocket(ctx, s, p, nil)
	}
	return runHTTP(ctx, s, operation, p, nil)
}

func transportFailure(ctx context.Context, err error, uncertain bool) *failure {
	if errors.Is(err, errLocal) {
		return fault("remoteRejected", errLocal.Error())
	}
	if uncertain {
		return fault("outcomeUnknown", "请求已交给网络传输，但未取得完整回执；请核实远端状态，不要自动重试")
	}
	if errors.Is(ctx.Err(), context.DeadlineExceeded) || errors.Is(err, context.DeadlineExceeded) {
		return fault("deadlineExceeded", "网络操作超时")
	}
	if errors.Is(ctx.Err(), context.Canceled) {
		return fault("cancelled", "网络操作已取消")
	}
	if errors.Is(err, errALPN) {
		return fault("unavailable", "远端未协商所选 HTTP 协议")
	}
	return fault("transport", "网络连接、TLS 校验或正文传输失败")
}

func requestFields(p parameters) http.Header {
	h := make(http.Header)
	h.Set("User-Agent", p.UserAgent)
	for _, f := range p.Headers {
		h.Add(f.Name, f.Value)
	}
	return h
}

func flattenHeaders(h http.Header) []field {
	keys := make([]string, 0, len(h))
	for k := range h {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	out := make([]field, 0, len(keys))
	for _, k := range keys {
		for _, v := range h[k] {
			out = append(out, field{k, v})
		}
	}
	return out
}

func responseHeaders(resp *http.Response) headersEvent {
	var length *uint64
	if resp.ContentLength >= 0 && resp.StatusCode != http.StatusSwitchingProtocols {
		n := uint64(resp.ContentLength)
		length = &n
	}
	return headersEvent{"headers", resp.StatusCode, resp.Proto, flattenHeaders(resp.Header), length}
}

func tlsOptions(base *tls.Config) *tls.Config {
	if base != nil {
		return base.Clone()
	}
	return &tls.Config{MinVersion: tls.VersionTLS12}
}

func tcpTransport(protocol string, cfg *tls.Config) *http.Transport {
	dialer := &net.Dialer{Timeout: 30 * time.Second}
	if protocol == "publicHttps" {
		dialer.Control = publicSocket
		protocol = "auto"
	}
	protocols := new(http.Protocols)
	protocols.SetHTTP1(protocol == "auto" || protocol == "http1")
	protocols.SetHTTP2(protocol == "auto" || protocol == "http2")
	protocols.SetUnencryptedHTTP2(protocol == "h2c")
	t := &http.Transport{Protocols: protocols, DisableCompression: true, MaxResponseHeaderBytes: headerBudget,
		TLSClientConfig: tlsOptions(cfg), TLSHandshakeTimeout: 10 * time.Second, DialContext: dialer.DialContext}
	if protocol == "http2" {
		// 仅设置 ALPN 列表并不阻止不支持 ALPN 的服务器回退到 HTTP/1.1。
		t.DialTLSContext = func(ctx context.Context, network, address string) (net.Conn, error) {
			c := tlsOptions(cfg)
			c.NextProtos = []string{"h2"}
			dial := tls.Dialer{NetDialer: dialer, Config: c}
			ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
			defer cancel()
			conn, err := dial.DialContext(ctx, network, address)
			if err != nil {
				return nil, err
			}
			if conn.(*tls.Conn).ConnectionState().NegotiatedProtocol != "h2" {
				_ = conn.Close()
				return nil, errALPN
			}
			return conn, nil
		}
	}
	return t
}

func port(u *url.URL) string {
	if p := u.Port(); p != "" {
		return p
	}
	if u.Scheme == "https" || u.Scheme == "wss" {
		return "443"
	}
	return "80"
}

func address(u *url.URL) (string, error) {
	host := u.Hostname()
	if !strings.Contains(host, ":") {
		var err error
		host, err = idna.Lookup.ToASCII(host)
		if err != nil {
			return "", err
		}
	}
	return net.JoinHostPort(host, port(u)), nil
}

func sameOrigin(a, b *url.URL) bool {
	return a.Scheme == b.Scheme && strings.EqualFold(a.Hostname(), b.Hostname()) && port(a) == port(b)
}

type outboundConn interface {
	RoundTrip(*http.Request) (*http.Response, error)
}

// 独占连接保证常规写操作不会经连接池或 HTTP/3 Transport 自动重发。
func connect(ctx context.Context, u *url.URL, protocol string, cfg *tls.Config) (outboundConn, func(), error) {
	addr, err := address(u)
	if err != nil {
		return nil, nil, err
	}
	if protocol == "http3" {
		c := tlsOptions(cfg)
		c.NextProtos = []string{http3.NextProtoH3}
		conn, err := quic.DialAddr(ctx, addr, c, nil) // 等待完整握手；不使用 DialAddrEarly。
		if err != nil {
			return nil, nil, err
		}
		t := &http3.Transport{DisableCompression: true, MaxResponseHeaderBytes: headerBudget}
		return t.NewClientConn(conn), func() { _ = conn.CloseWithError(0, "") }, nil
	}
	t := tcpTransport(protocol, cfg)
	conn, err := t.NewClientConn(ctx, u.Scheme, addr)
	if err != nil {
		return nil, nil, err
	}
	return conn, func() { _ = conn.Close() }, nil
}

func redirectTarget(u *url.URL, resp *http.Response, protocol string) (*url.URL, *failure) {
	switch resp.StatusCode {
	case 301, 302, 303, 307, 308:
	default:
		return nil, nil
	}
	if resp.Header.Get("Location") == "" {
		return nil, nil
	}
	next, err := resp.Location()
	if err != nil || !validTarget(next, false) {
		return nil, fault("remoteRejected", "重定向目标无效")
	}
	if u.Scheme == "https" && next.Scheme != "https" {
		return nil, fault("remoteRejected", "拒绝 HTTPS 下载重定向到明文地址")
	}
	if protocol == "h2c" && next.Scheme != "http" {
		return nil, fault("remoteRejected", "重定向与显式 h2c 协议冲突")
	}
	next.Fragment, next.RawFragment = "", ""
	return next, nil
}

func runHTTP(ctx context.Context, s *stream, operation string, p parameters, cfg *tls.Config) *failure {
	var body *streamBody
	var upload *meter
	var requestBody io.ReadCloser
	var length int64
	var multipartType string
	if p.body {
		bodyCtx, cancel := context.WithCancel(ctx)
		defer cancel()
		if operation == "upload" {
			upload = newMeter("uploading", p.ContentLength)
		}
		body = &streamBody{ctx: bodyCtx, cancel: cancel, s: s, length: p.ContentLength, pace: newPacing(p.Rate), meter: upload}
		requestBody = body
		length = -1
		if p.ContentLength != nil {
			length = int64(*p.ContentLength)
		}
		if p.Multipart != nil {
			wrapped, ct, size, err := wrapMultipart(body, p.Multipart)
			if err != nil {
				return invalid("multipart 封装后的正文长度或字段非法")
			}
			requestBody, multipartType, length = wrapped, ct, size
		} else if length == 0 {
			// net/http 将非空 Reader 的零长度解释为未知长度。
			if _, err := body.Read(make([]byte, 1)); err != io.EOF {
				if body.fault.Load() {
					return invalid("正文长度与声明不一致")
				}
				return transportFailure(ctx, err, false)
			}
			requestBody = http.NoBody
		}
	}
	mutating := p.Method != "GET" && p.Method != "HEAD" && p.Method != "OPTIONS" && p.Method != "TRACE"
	var requestWritten atomic.Bool
	ctx = httptrace.WithClientTrace(ctx, &httptrace.ClientTrace{WroteRequest: func(info httptrace.WroteRequestInfo) { requestWritten.Store(info.Err == nil) }})
	u, h := p.target, requestFields(p)
	for hop := 0; ; hop++ {
		req, err := http.NewRequestWithContext(ctx, p.Method, u.String(), requestBody)
		if err != nil {
			return invalid("不能构造 HTTP 请求")
		}
		req.Header, req.ContentLength, req.GetBody = h, length, nil
		if multipartType != "" {
			h.Set("Content-Type", multipartType)
		}
		conn, closeConn, err := connect(ctx, u, p.Protocol, cfg)
		if err != nil {
			return transportFailure(ctx, err, false)
		}
		if err := ctx.Err(); err != nil {
			closeConn()
			return transportFailure(ctx, err, false)
		}
		resp, err := conn.RoundTrip(req)
		if err != nil {
			closeConn()
			if !mutating && body != nil && body.fault.Load() {
				return invalid("正文长度或流消息不合法")
			}
			return transportFailure(ctx, err, mutating)
		}
		// 不把非 WebSocket 操作升级成双向网络隧道。
		if resp.StatusCode == http.StatusSwitchingProtocols {
			_ = resp.Body.Close()
			closeConn()
			return fault("remoteRejected", "普通 HTTP 操作不接受协议升级")
		}
		if operation == "download" {
			next, bad := redirectTarget(u, resp, p.Protocol)
			if next != nil || bad != nil {
				_ = resp.Body.Close()
				closeConn()
				if bad != nil {
					return bad
				}
				if hop >= 10 {
					return fault("remoteRejected", "下载重定向超过十跳")
				}
				if !sameOrigin(u, next) {
					h = http.Header{"User-Agent": []string{p.UserAgent}}
				}
				u = next
				continue
			}
		}
		defer closeConn()
		defer resp.Body.Close()
		info := responseHeaders(resp)
		if err := s.event(ctx, info); err != nil {
			return transportFailure(ctx, err, mutating)
		}
		accepted := resp.StatusCode >= 200 && resp.StatusCode < 300
		if operation != "request" && !accepted {
			return nil
		}
		if upload != nil {
			if !body.complete.Load() || !requestWritten.Load() {
				return transportFailure(ctx, errBody, mutating)
			}
			if err := s.event(ctx, upload.snapshot("transferComplete")); err != nil {
				return transportFailure(ctx, err, mutating)
			}
		}
		if bad := streamResponse(ctx, s, operation, p, resp, info.ContentLength, mutating && accepted); bad != nil {
			return bad
		}
		// 普通请求可在上传尚未结束时开始接收响应；成功终态仍需完整正文。
		if operation == "request" && p.body && accepted && (!body.complete.Load() || !requestWritten.Load()) {
			return transportFailure(ctx, errBody, mutating)
		}
		return nil
	}
}

func streamResponse(ctx context.Context, s *stream, operation string, p parameters, resp *http.Response, total *uint64, uncertain bool) *failure {
	var meter *meter
	var bps *uint64
	if operation == "download" {
		meter = newMeter("downloading", total)
	}
	if operation != "upload" && !p.body {
		bps = p.Rate
	}
	pace := newPacing(bps)
	buf := make([]byte, pace.chunk)
	for {
		n, err := resp.Body.Read(buf)
		if n > 0 {
			if e := pace.wait(ctx, n); e != nil {
				return transportFailure(ctx, e, uncertain)
			}
			if e := s.data(ctx, buf[:n]); e != nil {
				return transportFailure(ctx, e, uncertain)
			}
			if meter != nil {
				if e := meter.advance(ctx, s, n); e != nil {
					return transportFailure(ctx, e, uncertain)
				}
			}
		}
		if err == io.EOF {
			break
		}
		if err != nil {
			return transportFailure(ctx, err, uncertain)
		}
	}
	if len(resp.Trailer) > 0 {
		if err := s.event(ctx, trailersEvent{"trailers", flattenHeaders(resp.Trailer)}); err != nil {
			return transportFailure(ctx, err, uncertain)
		}
	}
	if meter != nil {
		complete := meter.snapshot("transferComplete")
		if total != nil && complete.BytesTransferred != *total {
			return transportFailure(ctx, io.ErrUnexpectedEOF, uncertain)
		}
		if err := s.event(ctx, complete); err != nil {
			return transportFailure(ctx, err, uncertain)
		}
	}
	return nil
}
