package admin

import (
	"encoding/json"
	"errors"
	"net/http"
	"strconv"

	"beacon/internal/store"
)

const (
	syncPageSize     = 1000
	syncMaxPush      = 1000
	syncMaxBody      = 4 << 20
	syncMaxKeyLen    = 512
	syncMaxValueSize = 256 << 10
)

type syncPush struct {
	store.SyncState
	Records []store.SyncRecord `json:"records"`
}

type syncPull struct {
	store.SyncState
	Records []store.SyncRecord `json:"records"`
	More    bool               `json:"more"`
}

// getSync returns the records written after ?since=<rev>.
func (h *Handler) getSync(w http.ResponseWriter, r *http.Request) {
	since, err := strconv.ParseInt(r.URL.Query().Get("since"), 10, 64)
	if err != nil || since < 0 {
		writeError(w, http.StatusBadRequest, "since must be a revision number (0 for everything)")
		return
	}
	state, recs, more, err := h.ctrl.SyncChanges(since, syncPageSize)
	if err != nil {
		h.log.Warn("sync pull failed", "err", err)
		writeError(w, http.StatusInternalServerError, "sync storage unavailable")
		return
	}
	writeJSON(w, http.StatusOK, syncPull{SyncState: state, Records: recs, More: more})
}

// postSync stores a TV's changes, or answers 409 when another TV wrote first.
func (h *Handler) postSync(w http.ResponseWriter, r *http.Request) {
	var req syncPush
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, syncMaxBody)).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid or oversized JSON body")
		return
	}
	if len(req.Records) > syncMaxPush {
		writeError(w, http.StatusBadRequest, "too many records in one request")
		return
	}
	for _, rec := range req.Records {
		if rec.Kind == "" || len(rec.Kind) > syncMaxKeyLen || rec.Key == "" || len(rec.Key) > syncMaxKeyLen ||
			len(rec.Value) == 0 || len(rec.Value) > syncMaxValueSize {
			writeError(w, http.StatusBadRequest, "every record needs a kind, a key and a value within the size limits")
			return
		}
	}
	state, err := h.ctrl.SyncPush(req.SyncState, req.Records)
	switch {
	case errors.Is(err, store.ErrSyncConflict):
		writeError(w, http.StatusConflict, "another TV synced first; pull and try again")
	case errors.Is(err, store.ErrSyncFull):
		writeError(w, http.StatusInsufficientStorage, "sync storage is full")
	case err != nil:
		h.log.Warn("sync push failed", "err", err)
		writeError(w, http.StatusInternalServerError, "sync storage unavailable")
	default:
		writeJSON(w, http.StatusOK, state)
	}
}
