package main

import (
	"encoding/json"
	"math"
	"mime"
	"net/url"
	"strings"
	"time"

	"golang.org/x/net/http/httpguts"
)

type field struct {
	Name  string `json:"name"`
	Value string `json:"value"`
}

type formPart struct {
	FieldName   string `json:"fieldName"`
	FileName    string `json:"fileName"`
	ContentType string `json:"contentType,omitempty"`
}

type parameters struct {
	URL           string    `json:"url"`
	UserAgent     string    `json:"userAgent"`
	Method        string    `json:"method"`
	Headers       []field   `json:"headers"`
	Query         *[]field  `json:"query"`
	Protocol      string    `json:"protocol"`
	TimeoutMS     *uint64   `json:"timeoutMs"`
	HasBody       *bool     `json:"hasBody"`
	ContentLength *uint64   `json:"contentLength"`
	Rate          *uint64   `json:"maxBytesPerSecond"`
	Multipart     *formPart `json:"multipart"`
	Subprotocols  []string  `json:"subprotocols"`

	target *url.URL
	body   bool
}

func invalid(message string) *failure { return fault("invalidArgument", message) }

func parseParameters(operation string, raw json.RawMessage) (parameters, *failure) {
	var p parameters
	if len(raw) == 0 || raw[0] != '{' || json.Unmarshal(raw, &p) != nil {
		return p, invalid("操作参数必须为对象，且字段类型须匹配")
	}
	u, err := url.Parse(p.URL)
	if err != nil || !validTarget(u, operation == "websocket") {
		return p, invalid("目标必须是所选操作支持的绝对地址，不得包含用户信息")
	}
	u.Fragment, u.RawFragment = "", ""
	p.target = u
	if p.Query != nil {
		if u.RawQuery != "" || u.ForceQuery {
			return p, invalid("不能同时指定 URL 查询和查询参数")
		}
		// 保留调用方给出的重复键及顺序；原始 URL 查询不解码、不重排。
		parts := make([]string, 0, len(*p.Query))
		for _, q := range *p.Query {
			parts = append(parts, url.QueryEscape(q.Name)+"="+url.QueryEscape(q.Value))
		}
		u.RawQuery = strings.Join(parts, "&")
	}
	if p.UserAgent == "" || !httpguts.ValidHeaderFieldValue(p.UserAgent) {
		return p, invalid("User-Agent 缺失或包含非法字符")
	}
	for _, h := range p.Headers {
		if !httpguts.ValidHeaderFieldName(h.Name) || !httpguts.ValidHeaderFieldValue(h.Value) {
			return p, invalid("请求头名称或值包含非法字符")
		}
		switch strings.ToLower(h.Name) {
		case "host", "content-length", "transfer-encoding", "trailer", "te", "upgrade", "connection", "proxy-connection", "proxy-authorization", "keep-alive", "user-agent":
			return p, invalid("请求头与 Worker 管理的路由、身份或报文边界冲突")
		}
		if operation == "websocket" && strings.HasPrefix(strings.ToLower(h.Name), "sec-websocket-") {
			return p, invalid("WebSocket 握手头由 Worker 管理")
		}
	}
	if p.TimeoutMS != nil && *p.TimeoutMS > uint64(math.MaxInt64/int64(time.Millisecond)) {
		return p, invalid("超时超出支持的范围")
	}
	if p.ContentLength != nil && *p.ContentLength > math.MaxInt64 {
		return p, invalid("正文长度超出支持的范围")
	}
	if p.Rate != nil && *p.Rate == 0 {
		return p, invalid("每秒字节限额必须大于零")
	}
	if p.Protocol == "" {
		p.Protocol = "auto"
	}
	switch p.Protocol {
	case "publicHttps":
		if operation != "download" || u.Scheme != "https" || len(p.Headers) != 0 {
			return p, invalid("公网下载仅接受不带自定义请求头的 HTTPS 下载")
		}
	case "auto", "http1":
	case "http2", "http3":
		if u.Scheme != "https" {
			return p, invalid("HTTP/2 或 HTTP/3 需要 HTTPS 地址")
		}
	case "h2c":
		if u.Scheme != "http" {
			return p, invalid("h2c 需要明文 HTTP 地址")
		}
	default:
		return p, invalid("不支持所选 HTTP 协议")
	}
	p.body = p.HasBody != nil && *p.HasBody
	switch operation {
	case "request":
		if p.Method == "" {
			p.Method = "GET"
		}
	case "download", "websocket":
		if p.Method != "" && p.Method != "GET" {
			return p, invalid("下载或 WebSocket 只允许 GET")
		}
		p.Method = "GET"
		if p.body || p.ContentLength != nil {
			return p, invalid("此操作没有请求正文")
		}
	case "upload":
		if p.Method == "" {
			p.Method = "POST"
		}
		if p.Method != "POST" && p.Method != "PUT" {
			return p, invalid("上传只允许 POST 或 PUT")
		}
		if p.HasBody != nil && !*p.HasBody {
			return p, invalid("上传必须包含文件正文")
		}
		p.body = true
	default:
		return p, invalid("不支持该操作")
	}
	// 防止 CONNECT 隧道及 QUIC 库用于显式启用 0-RTT 的特殊方法。
	upper := strings.ToUpper(p.Method)
	if !httpguts.ValidHeaderFieldName(p.Method) || upper == "CONNECT" || upper == "GET_0RTT" || upper == "HEAD_0RTT" {
		return p, invalid("HTTP 方法不合法或不能用于此 Worker")
	}
	if p.ContentLength != nil && !p.body && *p.ContentLength != 0 {
		return p, invalid("没有请求正文却指定了非零长度")
	}
	if p.Multipart != nil {
		m := p.Multipart
		if operation != "upload" || m.FieldName == "" || m.FileName == "" || !httpguts.ValidHeaderFieldValue(m.FieldName) || !httpguts.ValidHeaderFieldValue(m.FileName) || strings.ContainsAny(m.FieldName+m.FileName, "\t") {
			return p, invalid("multipart 文件字段非法或不适用")
		}
		if m.ContentType != "" {
			if _, _, err := mime.ParseMediaType(m.ContentType); err != nil || !httpguts.ValidHeaderFieldValue(m.ContentType) {
				return p, invalid("multipart 文件类型不合法")
			}
		}
		for _, h := range p.Headers {
			if strings.EqualFold(h.Name, "Content-Type") {
				return p, invalid("multipart 外层 Content-Type 由 Worker 根据边界生成")
			}
		}
	}
	if operation != "websocket" && len(p.Subprotocols) != 0 {
		return p, invalid("子协议仅适用于 WebSocket")
	}
	if operation == "websocket" {
		if p.Rate != nil {
			return p, invalid("文件传输限额不适用于 WebSocket")
		}
		if p.Protocol != "auto" && p.Protocol != "http1" {
			return p, invalid("RFC6455 握手需要 HTTP/1.1")
		}
		seen := make(map[string]bool)
		for _, v := range p.Subprotocols {
			if !httpguts.ValidHeaderFieldName(v) || seen[v] {
				return p, invalid("WebSocket 子协议为空、非法或重复")
			}
			seen[v] = true
		}
	}
	return p, nil
}

func validTarget(u *url.URL, ws bool) bool {
	if u == nil || u.Hostname() == "" || u.User != nil || u.Opaque != "" {
		return false
	}
	if ws {
		return u.Scheme == "ws" || u.Scheme == "wss"
	}
	return u.Scheme == "http" || u.Scheme == "https"
}
