// Candidate for History::suggest. Same rows, same order; reads only what can be in the answer.
#include "common.h"
#define KEEP "visit_count > 0 AND length(CAST(url AS BLOB)) <= 8192"
#define HIT  "(url LIKE '%' || ?1 || '%' ESCAPE '\\' OR title LIKE '%' || ?1 || '%' ESCAPE '\\')" // LIKE ignores ASCII case by itself
#define HOST "(url LIKE 'http%://' || ?1 || '%' ESCAPE '\\' OR url LIKE 'http%://www.' || ?1 || '%' ESCAPE '\\')"
#define COLS "SELECT url, substr(title, 1, 1024), frecency"
#define RANK " ORDER BY frecency DESC, last_visit DESC, id "
#ifndef LOOK
#define LOOK 32       // places read in rank order before judging whether the text is common
#endif
#define START 32      // characters of the address kept in places_start
#ifndef GRAMS
#define GRAMS 16
#endif
#define THIN 6        // common: at least one hit in six
#ifndef FEW
#define FEW 64       // at most this many candidates: look each one up; more: walk the rank index first
#endif
#ifndef PER
#define PER 100        // rank entries walked per candidate before looking them all up after all (about equal cost)
#endif
enum { WALKED, LOOKED, SCANNED }; static int path_n[3];
static int u8n(const char *s) { unsigned char c = *s; return c < 0x80 ? 1 : c < 0xE0 ? 2 : c < 0xF0 ? 3 : 4; }
static int chars(const char *s) { int n = 0; for (; *s; s += u8n(s)) n++; return n; }
static void term(char *out, const char *p, const char *end) { if (*out) strcat(out, " AND "); char *o = out + strlen(out); *o++ = '"'; for (; p < end; p++) { if (*p == '"') *o++ = '"'; *o++ = *p; } *o++ = '"'; *o = 0; }
// Trigrams that cover t (every third one and the last), at most `max`.
static void cover(char *out, const char *t, int max) {
  int n = chars(t); if (n < 3) return; const char *at[4096]; int k = 0; for (const char *p = t; *p && k < 4095; p += u8n(p)) at[k++] = p; at[k] = t + strlen(t); n = k;
  for (int i = n - 3, back = 1; i >= 0 && max-- > 0; i -= back++ < 3 ? 1 : 3) term(out, at[i], at[i + 3]); // the newest characters say most
}
static const char *tail(const char *t) { // past "https://www.", minus two characters so that a trigram still spans the seam
  const char *p = t; if (!strncmp(p, "https://", 8)) p += 8; else if (!strncmp(p, "http://", 7)) p += 7; if (!strncmp(p, "www.", 4)) p += 4;
  return p == t || !*p ? t : p - 2; }
static sqlite3_stmt *prep(sqlite3 *db, const char *sql) { sqlite3_stmt *s; if (sqlite3_prepare_v2(db, sql, -1, &s, 0)) die(db, sql); return s; }
static void take(sqlite3 *db, sqlite3_stmt *s, Rows *o) { int rc; while ((rc = sqlite3_step(s)) == SQLITE_ROW) push(o, s); if (rc != SQLITE_DONE) die(db, "take"); }
typedef struct Set { uint64_t *bits; int64_t words, count; } Set;   // candidate ids: one bit per place
#define STALE "SELECT id FROM places_stale" // titles changed since they were indexed: always looked at
static void collect(sqlite3 *, const char *, const char *, const char *, struct Set *);
static void text_set(sqlite3 *db, const char *q, struct Set *o) { collect(db, "SELECT rowid FROM places_url WHERE places_url MATCH ?1", q, 0, o); collect(db, "SELECT rowid FROM places_title WHERE places_title MATCH ?1", q, 0, o); collect(db, STALE, "", 0, o); }
static void term_set(sqlite3 *db, const char *lo, const char *hi, struct Set *o) { collect(db, "SELECT doc FROM places_url_terms WHERE term >= ?1 AND term < ?2", lo, hi, o); collect(db, "SELECT doc FROM places_title_terms WHERE term >= ?1 AND term < ?2", lo, hi, o); collect(db, STALE, "", 0, o); }
static void bind(sqlite3_stmt *s, const char *pat, int64_t lim) { sqlite3_bind_text(s, 1, pat, -1, SQLITE_TRANSIENT); sqlite3_bind_int64(s, 2, lim); }
static void collect(sqlite3 *db, const char *sql, const char *a, const char *b, Set *o) {
  sqlite3_stmt *s = prep(db, sql); sqlite3_bind_text(s, 1, a, -1, SQLITE_TRANSIENT); if (b) sqlite3_bind_text(s, 2, b, -1, SQLITE_TRANSIENT); int rc;
  while ((rc = sqlite3_step(s)) == SQLITE_ROW) { int64_t id = sqlite3_column_int64(s, 0), w = id >> 6; if (id < 0) continue;
    if (w >= o->words) { int64_t n = (w + 1) * 3 / 2; o->bits = realloc(o->bits, n * 8); memset(o->bits + o->words, 0, (n - o->words) * 8); o->words = n; n_alloc++; b_alloc += n * 8; }
    uint64_t m = 1ull << (id & 63); if (!(o->bits[w] & m)) { o->bits[w] |= m; o->count++; } }
  if (rc != SQLITE_DONE) die(db, "collect"); sqlite3_finalize(s); }
static void recount(Set *a) { a->count = 0; for (int64_t i = 0; i < a->words; i++) a->count += __builtin_popcountll(a->bits[i]); }
static void both(Set *a, const Set *b) { for (int64_t i = 0; i < a->words; i++) a->bits[i] &= i < b->words ? b->bits[i] : 0; recount(a); }
static void without(Set *a, const Set *b) { for (int64_t i = 0; i < a->words && i < b->words; i++) a->bits[i] &= ~b->bits[i]; recount(a); }
typedef struct { double f; int64_t at, id; } Rank;
static int by_rank(const void *x, const void *y) { const Rank *a = x, *b = y; if (a->f != b->f) return a->f < b->f ? 1 : -1; if (a->at != b->at) return a->at < b->at ? 1 : -1; return (a->id > b->id) - (a->id < b->id); }
static int cand_seen, cand_read; static Set kept; static int learned; // learned: `kept` is exactly the set's places that contain the text
// The best `lim` places of the set that pass the exact test, in the order of the baseline.
static void best(sqlite3 *db, const Set *set, int host, const char *pat, int lim, Rows *o) {
  if (!set->count) return; char q[2048]; int end = o->n + lim, n0 = o->n; cand_seen += set->count;
  snprintf(q, sizeof q, COLS " FROM places WHERE id = ?2 AND " KEEP " AND %s AND %s%s", HIT, host ? "" : "NOT ", HOST); sqlite3_stmt *row = prep(db, q); sqlite3_bind_text(row, 1, pat, -1, SQLITE_TRANSIENT);
  #define TRY(ID) { sqlite3_bind_int64(row, 2, ID); if (sqlite3_step(row) == SQLITE_ROW) push(o, row); if (sqlite3_reset(row)) die(db, "row"); cand_read++; }
  int64_t left = set->count;
  if (set->count > FEW) { // many: walk the ranking (index only) and read a row only when its id is a candidate
    int64_t steps = set->count * PER; int tried = 0; path_n[WALKED]++;
    sqlite3_stmt *s = prep(db, "SELECT id FROM places INDEXED BY places_rank ORDER BY frecency DESC, last_visit DESC, id");
    while (steps-- > 0 && left && o->n < end && !(tried >= LOOK && (int64_t)lim * tried > set->count * (o->n - n0 + 1)) && sqlite3_step(s) == SQLITE_ROW) { int64_t id = sqlite3_column_int64(s, 0); if (id >= 0 && (id >> 6) < set->words && set->bits[id >> 6] >> (id & 63) & 1) { left--; tried++; TRY(id) } }
    sqlite3_finalize(s); if (o->n == end || !left) goto done; while (o->n > n0) { o->n--; free(o->r[o->n].url); free(o->r[o->n].title); }
  }
  path_n[LOOKED]++; Rank *r = malloc(lim * 2 * sizeof *r); n_alloc++; b_alloc += lim * 2 * sizeof *r; int n = 0; // test and rank in id order, keep the best `lim`
  snprintf(q, sizeof q, "SELECT frecency, last_visit, " KEEP " AND %s%s FROM places WHERE id = ?2 AND %s", host ? "" : "NOT ", HOST, HIT); if (!host) { kept.bits = calloc(set->words, 8); kept.words = set->words; kept.count = 0; n_alloc++; b_alloc += set->words * 8; learned = 1; } sqlite3_stmt *k = prep(db, q); sqlite3_bind_text(k, 1, pat, -1, SQLITE_TRANSIENT);
  for (int64_t w = 0; w < set->words; w++) for (uint64_t m = set->bits[w]; m; m &= m - 1) { int64_t id = w * 64 + __builtin_ctzll(m); sqlite3_bind_int64(k, 2, id); cand_read++;
    if (sqlite3_step(k) == SQLITE_ROW) { if (!host) { kept.bits[w] |= m & -m; kept.count++; } if (sqlite3_column_int(k, 2)) r[n++] = (Rank){sqlite3_column_double(k, 0), sqlite3_column_int64(k, 1), id}; if (n == lim * 2) { qsort(r, n, sizeof *r, by_rank); n = lim; } } if (sqlite3_reset(k)) die(db, "k"); }
  sqlite3_finalize(k); qsort(r, n, sizeof *r, by_rank); for (int i = 0; i < n && o->n < end; i++) TRY(r[i].id) free(r);
done: sqlite3_finalize(row);
}
static struct { char t[1024]; Set s; int change; int valid; } last; static int passes, reused;
static void copy_set(Set *o, const Set *a) { o->bits = malloc(a->words * 8); memcpy(o->bits, a->bits, a->words * 8); o->words = a->words; o->count = a->count; n_alloc++; b_alloc += a->words * 8; }
static int version(sqlite3 *db) { static sqlite3 *of; static sqlite3_stmt *s; if (of != db) { sqlite3_finalize(s); s = prep(db, "PRAGMA data_version"); of = db; } // data_version: another connection wrote
  sqlite3_step(s); int v = sqlite3_column_int(s, 0); sqlite3_reset(s); return v * 1000003 + sqlite3_total_changes(db); }
static void hits(sqlite3 *db, const char *t, const char *pat, Set *o) {
  if (last.valid && last.change == version(db) && strstr(t, last.t)) { copy_set(o, &last.s); reused++; return; }
  passes++; collect(db, "SELECT id FROM places WHERE " HIT, pat, 0, o);
  if (strlen(t) < sizeof last.t) { free(last.s.bits); copy_set(&last.s, o); strcpy(last.t, t); last.change = version(db); last.valid = 1; } }
static void next_text(char *o, const char *t) { strcpy(o, t); int n = strlen(o); o[n] = (char)0xF4; o[n + 1] = (char)0x8F; o[n + 2] = (char)0xBF; o[n + 3] = (char)0xBF; o[n + 4] = 0; }
static void candidate(sqlite3 *db, const char *t, int limit, Rows *out) {
  int want = limit * 4, n = chars(t); char *pat = like_escape(t); Rows rest = {0}; Set set = {0}, all = {0};
  // 1. The top of the ranking, for as long as the text is common there.
  char w[2048]; snprintf(w, sizeof w, "SELECT url, substr(title, 1, 1024), frecency, " KEEP " AND %s, %s FROM places INDEXED BY places_rank ORDER BY frecency DESC, last_visit DESC, id", HIT, HOST);
  sqlite3_stmt *s = prep(db, w); sqlite3_bind_text(s, 1, pat, -1, SQLITE_TRANSIENT); int rc = SQLITE_DONE, seen = 0, whole = 0, thin = n < 3 ? THIN * 3 : THIN;
  while (out->n < want) {
    if (seen >= LOOK && out->n * thin < seen && (rest.n >= want || rest.n * thin < seen)) break;
    if ((rc = sqlite3_step(s)) != SQLITE_ROW) { whole = 1; break; }
    seen++; if (sqlite3_column_int(s, 3)) { int host = sqlite3_column_int(s, 4); if (host) push(out, s); else if (rest.n < want) push(&rest, s); }
  }
  if (rc != SQLITE_ROW && rc != SQLITE_DONE) die(db, "walk"); sqlite3_finalize(s);
  if (out->n == want) goto done;
  if (whole) { for (int i = 0; i < rest.n && out->n < want; i++) { out->r[out->n++] = rest.r[i]; rest.r[i].url = rest.r[i].title = 0; } goto done; } // a small history was read whole
  // 2. Every place whose address starts with the text at a host (also a host inside an address).
  char *q = calloc(1, strlen(t) * 6 + 256), *lo = malloc(strlen(t) + 16), *hi = malloc(strlen(t) + 16); int m_ready = 0, deep;
  for (int www = 0; www < 2; www++) { sprintf(lo, "%s%s", www ? "www." : "", t); char *e = lo; for (int i = 0; i < START && *e; i++) e += u8n(e); *e = 0; next_text(hi, lo);
    collect(db, "SELECT id FROM places INDEXED BY places_start WHERE lower(substr(url, instr(url, '://') + 3, 32)) >= ?1 AND lower(substr(url, instr(url, '://') + 3, 32)) < ?2", lo, hi, &set);
    collect(db, "SELECT id FROM places INDEXED BY places_inner WHERE instr(substr(url, instr(url, '://') + 3), '://') > 0 AND lower(substr(substr(url, instr(url, '://') + 3), instr(substr(url, instr(url, '://') + 3), '://') + 3, 32)) >= ?1 AND lower(substr(substr(url, instr(url, '://') + 3), instr(substr(url, instr(url, '://') + 3), '://') + 3, 32)) < ?2", lo, hi, &set); }
  int before = set.count; collect(db, "SELECT id FROM places INDEXED BY places_deep WHERE instr(substr(substr(url, instr(url, '://') + 3), instr(substr(url, instr(url, '://') + 3), '://') + 3), '://') > 0", "", 0, &set); deep = set.count > before; // three or more schemes in one address: always looked at
  int exact = n + 4 <= START; if (n >= 3) cover(q, tail(t), GRAMS);
  if (!exact && set.count > FEW && *q) { hits(db, t, pat, &all); m_ready = 1; both(&set, &all); }
  clear_rows(out); best(db, &set, 1, pat, want, out);
  // 3. The other places, unless the top already holds enough of them.
  int need = want - out->n;
  if (need > 0 && rest.n >= need) { for (int i = 0; i < need; i++) { out->r[out->n++] = rest.r[i]; rest.r[i].url = rest.r[i].title = 0; } }
  else if (need > 0) {
    if (!m_ready) { hits(db, t, pat, &all); }
    if (exact && !deep) without(&all, &set);
    learned = 0; best(db, &all, 0, pat, need, out);
    if (learned) { for (int64_t i = 0; i < kept.words && i < set.words && exact && !deep; i++) kept.bits[i] |= set.bits[i]; // the host hits taken out above contain it too
      if (set.words <= kept.words || !(exact && !deep)) { recount(&kept); free(last.s.bits); last.s = kept; snprintf(last.t, sizeof last.t, "%s", t); last.change = version(db); last.valid = strlen(t) < sizeof last.t; } else free(kept.bits); }
  }
  free(q); free(lo); free(hi); free(set.bits); free(all.bits);
done: clear_rows(&rest); free(pat);
}
