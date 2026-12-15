package main

import (
	"context"
	"errors"
	"net/http"
	"net/url"
	"testing"
)

func TestPublicDownloadEveryHop(t *testing.T) {
	local, _ := url.Parse("https://127.0.0.1:1/file")
	if _, _, err := connect(context.Background(), local, "publicHttps", nil); !errors.Is(err, errLocal) {
		t.Fatalf("实际拨号没有按公网下载规则拒绝：%v", err)
	}
	for _, addr := range []string{"127.0.0.1:443", "[::ffff:127.0.0.1]:443", "192.168.1.2:443", "100.64.1.2:443", "[::1]:443", "[fd00::1]:443", "169.254.169.254:443", "[64:ff9b::7f00:1]:443"} {
		if publicSocket("tcp", addr, nil) == nil {
			t.Fatal(addr)
		}
	}
	u, _ := url.Parse("https://source.invalid/release.jar")
	for _, tc := range []struct {
		target  string
		allowed bool
	}{{"https://1.1.1.1/file", true}, {"https://[2606:4700:4700::1111]/file", true}, {"https://10.0.0.1/file", false}, {"http://1.1.1.1/file", false}} {
		resp := &http.Response{Request: &http.Request{URL: u}, StatusCode: 302, Header: http.Header{"Location": []string{tc.target}}}
		next, bad := redirectTarget(u, resp, "publicHttps")
		ok := false
		if bad == nil && next != nil {
			addr, _ := address(next)
			ok = publicSocket("tcp", addr, nil) == nil
		}
		if ok != tc.allowed {
			t.Fatal(tc.target)
		}
	}
	for _, tc := range []struct {
		raw string
		ok  bool
	}{
		{`{"url":"http://127.0.0.1/file","userAgent":"test","protocol":"publicHttps"}`, false},
		{`{"url":"https://cdn.invalid/file","userAgent":"test","protocol":"publicHttps"}`, true},
		{`{"url":"http://127.0.0.1/file","userAgent":"test"}`, true},
	} {
		if _, bad := parseParameters("download", []byte(tc.raw)); (bad == nil) != tc.ok {
			t.Fatal(tc.raw)
		}
	}
}
