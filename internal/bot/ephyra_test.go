//go:build ephyra

package bot

import (
	"encoding/json"
	"errors"
	"io"
	"os"
	"testing"
	"time"
)

// TestEphyraBridge exposes real Go functions only in an opt-in test binary.
// Requests and responses are JSON lines; byte outputs use JSON's base64
// encoding so invalid UTF-8 cannot be hidden by string serialization.
func TestEphyraBridge(t *testing.T) {
	if os.Getenv("EPHYRA_BRIDGE") != "1" {
		t.Skip("run through mise run test-ephyra")
	}

	decoder := json.NewDecoder(os.Stdin)
	encoder := json.NewEncoder(os.Stdout)
	for {
		var request struct {
			Operation string `json:"operation"`
			Text      string `json:"text"`
			Bytes     []byte `json:"bytes"`
			Offset    int    `json:"offset"`
			Length    int    `json:"length"`
			Limit     int    `json:"limit"`
			Window    int64  `json:"window"`
			Steps     []struct {
				Key string `json:"key"`
				At  int64  `json:"at"`
			} `json:"steps"`
		}
		if err := decoder.Decode(&request); errors.Is(err, io.EOF) {
			return
		} else if err != nil {
			t.Fatal(err)
		}

		var response any
		switch request.Operation {
		case "entity":
			start, end, ok := utf16EntityRangeToByteRange(request.Text, request.Offset, request.Length)
			response = map[string]any{"start": start, "end": end, "ok": ok}
		case "truncate":
			response = map[string]any{"text": []byte(truncateRunes(request.Text, request.Limit))}
		case "normalize":
			response = map[string]any{"text": []byte(normalizeGeneratedTelegramMarkdown(string(request.Bytes)))}
		case "markdown":
			response = map[string]any{
				"plain":     []byte(plainTelegramMarkdownText(string(request.Bytes))),
				"formatted": []byte(formatTelegramMarkdown(string(request.Bytes))),
			}
		case "usernames":
			names, err := parseAllowedUsernames(request.Text)
			response = map[string]any{"names": names, "ok": err == nil}
		case "stock":
			symbol, days, quoteErr := parseStockCommand(request.Text)
			analysisSymbol, analysisErr := parseStockAnalysisCommand(request.Text)
			response = map[string]any{
				"symbol": symbol, "days": days, "ok": quoteErr == nil,
				"analysis_symbol": analysisSymbol, "analysis_ok": analysisErr == nil,
			}
		case "xlinks":
			response = map[string]any{"links": extractFixedXLinks(request.Text)}
		case "urls":
			urls, question := extractQuestionURLs(nil, request.Text, "", request.Limit)
			response = map[string]any{"urls": urls, "question": question}
		case "rate_trace":
			limiter := newMemoryRateLimiter(request.Limit, time.Duration(request.Window))
			results := make([]map[string]any, 0, len(request.Steps))
			for _, step := range request.Steps {
				ok, retry := limiter.allow(step.Key, time.Unix(0, step.At))
				results = append(results, map[string]any{"ok": ok, "retry": int64(retry)})
			}
			response = results
		default:
			t.Fatalf("unknown Ephyra operation %q", request.Operation)
		}
		if err := encoder.Encode(response); err != nil {
			t.Fatal(err)
		}
	}
}
