package bot

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
	"google.golang.org/genai"
)

func TestNewGeminiExplainer_ProxyURL(t *testing.T) {
	connects := make(chan string, 1)
	proxy := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodConnect {
			select {
			case connects <- r.Host:
			default:
			}
		}
		w.WriteHeader(http.StatusForbidden)
	}))
	t.Cleanup(proxy.Close)

	t.Setenv("GEMINI_PROXY_URL", proxy.URL)
	explainer, err := newGeminiExplainer(context.Background(), "fake-key", "", 0)
	require.NoError(t, err)

	_, err = explainer.generator.GenerateContent(
		context.Background(), explainer.model, genai.Text("hi"), nil,
	)
	require.Error(t, err)

	// The request has finished, so a proxied call has already been recorded.
	select {
	case host := <-connects:
		require.Equal(t, "generativelanguage.googleapis.com:443", host)
	default:
		t.Fatal("Gemini request did not go through GEMINI_PROXY_URL")
	}
}

func TestNewGeminiExplainer_InvalidProxyURL(t *testing.T) {
	for _, raw := range []string{"not a url", "100.116.4.67:8888", "http://"} {
		t.Run(raw, func(t *testing.T) {
			t.Setenv("GEMINI_PROXY_URL", raw)
			_, err := newGeminiExplainer(context.Background(), "fake-key", "", 0)
			require.ErrorContains(t, err, "invalid GEMINI_PROXY_URL")
			_, err = newStockAnalyzer(context.Background(), "fake-key", "", 0, 0)
			require.ErrorContains(t, err, "invalid GEMINI_PROXY_URL")
		})
	}
}

func TestNewGeminiExplainer_EmptyKey(t *testing.T) {
	tests := []struct {
		name string
		key  string
	}{
		{"empty string", ""},
		{"whitespace only", "   "},
		{"tabs and spaces", " \t "},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			_, err := newGeminiExplainer(context.Background(), tt.key, "", 0)
			if err == nil {
				t.Fatal("expected error for empty/whitespace key")
			}
			if !strings.Contains(err.Error(), "API key is required") {
				t.Fatalf("expected 'API key is required' error, got %q", err.Error())
			}
		})
	}
}
