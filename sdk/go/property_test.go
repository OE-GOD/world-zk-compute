package worldzk

// Property tests: each statement is checked over many generated inputs with
// testing/quick, next to the single-case tests in client_test.go.

import (
	"encoding/json"
	"io"
	"math/rand"
	"net/http"
	"net/http/httptest"
	"net/url"
	"reflect"
	"strconv"
	"strings"
	"testing"
	"testing/quick"
)

// urlAlphabet leans toward characters with a meaning in a URL.
const urlAlphabet = "ab09/?#&=%+ .~:@;,é"

func randURLish(r *rand.Rand) string {
	runes := []rune(urlAlphabet)
	n := r.Intn(12)
	var b strings.Builder
	for i := 0; i < n; i++ {
		b.WriteRune(runes[r.Intn(len(runes))])
	}
	return b.String()
}

func urlishString(v []reflect.Value, r *rand.Rand) {
	v[0] = reflect.ValueOf(randURLish(r))
}

func urlishStringAndInt(v []reflect.Value, r *rand.Rand) {
	v[0] = reflect.ValueOf(randURLish(r))
	v[1] = reflect.ValueOf(r.Intn(2000) - 100)
}

// recorder is a server that keeps the last request and answers `answer`.
type recorder struct {
	srv    *httptest.Server
	method string
	path   string // escaped path, as sent
	query  url.Values
	body   []byte
}

func newRecorder(answer string) *recorder {
	rec := &recorder{}
	rec.srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		rec.method = r.Method
		rec.path = r.URL.EscapedPath()
		rec.query = r.URL.Query()
		rec.body, _ = io.ReadAll(r.Body)
		writeRaw(w, answer)
	}))
	return rec
}

// Prove always sends the features as a JSON array holding the given values;
// a nil slice is an empty array, never null.
func TestPropertyProveSendsFeaturesAsArray(t *testing.T) {
	rec := newRecorder(`{}`)
	defer rec.srv.Close()
	c := New(rec.srv.URL, "")

	prop := func(modelID string, features []float64, sendNil bool) bool {
		if sendNil {
			features = nil
		}
		if _, err := c.Prove(modelID, features); err != nil {
			t.Logf("Prove error: %v", err)
			return false
		}
		var sent map[string]json.RawMessage
		if err := json.Unmarshal(rec.body, &sent); err != nil {
			return false
		}
		raw := strings.TrimSpace(string(sent["features"]))
		if !strings.HasPrefix(raw, "[") {
			t.Logf("features sent as %s", raw)
			return false
		}
		var got []float64
		if err := json.Unmarshal(sent["features"], &got); err != nil {
			return false
		}
		if len(features) == 0 {
			return len(got) == 0
		}
		return reflect.DeepEqual(got, features)
	}
	if err := quick.Check(prop, nil); err != nil {
		t.Error(err)
	}
}

// Verify and GetReceipt put any proof ID into the URL as one path segment
// that decodes back to the ID, with no query string.
func TestPropertyProofIDIsOnePathSegment(t *testing.T) {
	rec := newRecorder(`{}`)
	defer rec.srv.Close()
	c := New(rec.srv.URL, "")

	check := func(id, want string) bool {
		segs := strings.Split(rec.path, "/")
		// "", "proofs", <id>, "verify"|"receipt"
		if len(segs) != 4 || segs[1] != "proofs" || segs[3] != want || len(rec.query) != 0 {
			t.Logf("id %q sent as %q", id, rec.path)
			return false
		}
		got, err := url.PathUnescape(segs[2])
		return err == nil && got == id
	}
	prop := func(id string) bool {
		if id == "." || id == ".." {
			return true // refused by the services as path segments; not this property
		}
		if _, err := c.Verify(id); err != nil {
			t.Logf("Verify(%q): %v", id, err)
			return false
		}
		if rec.method != "POST" || !check(id, "verify") {
			return false
		}
		if _, err := c.GetReceipt(id); err != nil {
			t.Logf("GetReceipt(%q): %v", id, err)
			return false
		}
		return rec.method == "GET" && check(id, "receipt")
	}
	if err := quick.Check(prop, &quick.Config{MaxCount: 300, Values: urlishString}); err != nil {
		t.Error(err)
	}
}

// ListProofs sends the model filter and limit as query parameters that the
// server reads back unchanged, whatever characters the model holds.
func TestPropertyListProofsQueryRoundTrips(t *testing.T) {
	rec := newRecorder(`{"proofs":[]}`)
	defer rec.srv.Close()
	c := New(rec.srv.URL, "")

	prop := func(model string, limit int) bool {
		if _, err := c.ListProofs(model, limit); err != nil {
			t.Logf("ListProofs(%q, %d): %v", model, limit, err)
			return false
		}
		if rec.path != "/proofs" {
			t.Logf("model %q sent as path %q", model, rec.path)
			return false
		}
		want := url.Values{}
		if limit > 0 {
			want.Set("limit", strconv.Itoa(limit))
		}
		if model != "" {
			want.Set("model", model)
		}
		if !reflect.DeepEqual(rec.query, want) && !(len(rec.query) == 0 && len(want) == 0) {
			t.Logf("model %q limit %d: server read %v", model, limit, rec.query)
			return false
		}
		return true
	}
	if err := quick.Check(prop, &quick.Config{MaxCount: 300, Values: urlishStringAndInt}); err != nil {
		t.Error(err)
	}
}

// UploadModel sends a valid JSON model as the JSON value itself (not as a
// string holding it), always with a name.
func TestPropertyUploadModelSendsJSONValue(t *testing.T) {
	rec := newRecorder(`{}`)
	defer rec.srv.Close()
	c := New(rec.srv.URL, "")

	prop := func(keys []string, vals []float64, name string) bool {
		model := map[string]float64{}
		for i, k := range keys {
			if i < len(vals) {
				model[k] = vals[i]
			}
		}
		modelJSON, _ := json.Marshal(model)
		if _, err := c.UploadModel(string(modelJSON), name, ""); err != nil {
			t.Logf("UploadModel: %v", err)
			return false
		}
		var sent struct {
			ModelJSON json.RawMessage `json:"model_json"`
			Name      string          `json:"name"`
		}
		if err := json.Unmarshal(rec.body, &sent); err != nil {
			return false
		}
		var got map[string]float64
		if err := json.Unmarshal(sent.ModelJSON, &got); err != nil {
			t.Logf("model_json sent as %s", sent.ModelJSON)
			return false
		}
		wantName := name
		if wantName == "" {
			wantName = DefaultModelName
		}
		return reflect.DeepEqual(got, model) && sent.Name == wantName
	}
	if err := quick.Check(prop, nil); err != nil {
		t.Error(err)
	}
}
