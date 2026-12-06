package main

import (
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
)

const (
	maxFrame   = 4 << 20
	maxData    = 64 << 10
	maxWS      = 1 << 20
	window     = 4
	maxStreams = 16
)

var errWire = errors.New("invalid IPC frame")

type failure struct {
	Code    string `json:"code"`
	Message string `json:"message"`
}

func fault(code, message string) *failure { return &failure{code, message} }

type packet struct {
	Kind  string          `json:"kind"`
	Data  string          `json:"data,omitempty"`
	Value json.RawMessage `json:"value,omitempty"`
	Error *failure        `json:"error,omitempty"`
}

type frame struct {
	Type           string          `json:"type"`
	IPCMajor       int             `json:"ipcMajor,omitempty"`
	BridgeProtocol int             `json:"bridgeProtocol,omitempty"`
	StreamID       uint64          `json:"streamId"`
	Operation      string          `json:"operation,omitempty"`
	Params         json.RawMessage `json:"params,omitempty"`
	Side           string          `json:"side,omitempty"`
	Packet         *packet         `json:"packet,omitempty"`
}

type provider struct {
	ProviderID string   `json:"providerId"`
	Contract   string   `json:"contract"`
	Version    int      `json:"version"`
	Operations []string `json:"operations"`
}

var ready = struct {
	Type           string     `json:"type"`
	IPCMajor       int        `json:"ipcMajor"`
	BridgeProtocol int        `json:"bridgeProtocol"`
	PluginID       string     `json:"pluginId"`
	Version        string     `json:"version"`
	Actions        []any      `json:"actions"`
	Exports        []provider `json:"exports"`
}{"ready", 1, 1, "network.egress", "0.1.0", []any{}, []provider{{"network.egress", "gsm.network", 1, []string{"request", "download", "upload", "websocket"}}}}

func readFrame(r io.Reader) (frame, error) {
	var f frame
	var length [4]byte
	if _, err := io.ReadFull(r, length[:]); err != nil {
		return f, err
	}
	n := binary.BigEndian.Uint32(length[:])
	if n == 0 || n > maxFrame {
		return f, errWire
	}
	b := make([]byte, n)
	if _, err := io.ReadFull(r, b); err != nil {
		return f, err
	}
	if json.Unmarshal(b, &f) != nil || f.Type == "" {
		return f, errWire
	}
	return f, nil
}

func writeFrame(w io.Writer, value any) error {
	b, err := json.Marshal(value)
	if err != nil || len(b) > maxFrame {
		return errWire
	}
	var length [4]byte
	binary.BigEndian.PutUint32(length[:], uint32(len(b)))
	for _, part := range [][]byte{length[:], b} {
		n, err := w.Write(part)
		if err != nil {
			return err
		}
		if n != len(part) {
			return io.ErrShortWrite
		}
	}
	return nil
}

func decodeData(s string) ([]byte, bool) {
	if len(s) == 0 || len(s) > base64.StdEncoding.EncodedLen(maxData) {
		return nil, false
	}
	b, err := base64.StdEncoding.Strict().DecodeString(s)
	return b, err == nil && len(b) <= maxData && base64.StdEncoding.EncodeToString(b) == s
}
