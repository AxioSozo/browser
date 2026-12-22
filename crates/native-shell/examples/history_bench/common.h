// Harness shared by the bench and the checks: product PRAGMAs, counted SQLite heap, baseline SQL verbatim.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <stdint.h>
#include "sqlite3.h"
static uint64_t n_alloc, b_alloc; static sqlite3_mem_methods real_mem;
static void *c_malloc(int n) { n_alloc++; b_alloc += n; return real_mem.xMalloc(n); }
static void *c_realloc(void *p, int n) { n_alloc++; b_alloc += n; return real_mem.xRealloc(p, n); }
static void count_heap(void) {
  sqlite3_config(SQLITE_CONFIG_GETMALLOC, &real_mem);
  static sqlite3_mem_methods m; m = real_mem; m.xMalloc = c_malloc; m.xRealloc = c_realloc;
  if (sqlite3_config(SQLITE_CONFIG_MALLOC, &m)) { puts("malloc hook refused"); exit(1); }
}
static inline uint64_t cpu_ns(void) { return clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID); }
static inline uint64_t wall_ns(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW); }
static void die(sqlite3 *db, const char *w) { fprintf(stderr, "%s: %s\n", w, sqlite3_errmsg(db)); exit(1); }
static void run(sqlite3 *db, const char *sql) { if (sqlite3_exec(db, sql, 0, 0, 0)) die(db, sql); }
static sqlite3 *open_db(const char *path) {
  sqlite3 *db; if (sqlite3_open(path, &db)) die(db, path);
  run(db, "PRAGMA cache_size = -128; PRAGMA mmap_size = 0; PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;"
          "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;");
  return db;
}
typedef struct { char *url, *title; double frecency; } Row;
typedef struct { Row r[256]; int n; } Rows;
static void clear_rows(Rows *o) { for (int i = 0; i < o->n; i++) { free(o->r[i].url); free(o->r[i].title); } o->n = 0; }
static void push(Rows *o, sqlite3_stmt *s) {
  Row *r = &o->r[o->n++]; const char *u = (const char *)sqlite3_column_text(s, 0), *t = (const char *)sqlite3_column_text(s, 1);
  r->url = strdup(u ? u : ""); r->title = strdup(t ? t : ""); r->frecency = sqlite3_column_double(s, 2);
}
static int same(const Rows *a, const Rows *b) {
  if (a->n != b->n) return 0;
  for (int i = 0; i < a->n; i++) if (strcmp(a->r[i].url, b->r[i].url) || strcmp(a->r[i].title, b->r[i].title) || a->r[i].frecency != b->r[i].frecency) return 0;
  return 1;
}
static char *like_escape(const char *t) {
  char *o = malloc(strlen(t) * 2 + 1), *p = o;
  for (; *t; t++) { if (*t == '%' || *t == '_' || *t == '\\') *p++ = '\\'; *p++ = *t; }
  *p = 0; return o;
}
// crates/native-shell/src/history.rs, History::suggest, verbatim (blob 9035777a7).
static const char *BASE_SQL =
  "SELECT url, substr(title, 1, 1024), frecency FROM places "
  "WHERE visit_count > 0 AND length(CAST(url AS BLOB)) <= 8192 AND (url LIKE '%' || ?1 || '%' ESCAPE '\\' OR lower(title) LIKE '%' || ?1 || '%' ESCAPE '\\') "
  "ORDER BY (url LIKE 'http%://' || ?1 || '%' ESCAPE '\\' OR url LIKE 'http%://www.' || ?1 || '%' ESCAPE '\\') DESC, "
  "frecency DESC, last_visit DESC LIMIT ?2";
static void baseline(sqlite3 *db, const char *text, int limit, Rows *out) {
  char *p = like_escape(text); sqlite3_stmt *s;
  if (sqlite3_prepare_v2(db, BASE_SQL, -1, &s, 0)) die(db, "prepare");
  sqlite3_bind_text(s, 1, p, -1, SQLITE_TRANSIENT); sqlite3_bind_int64(s, 2, (sqlite3_int64)limit * 4);
  while (sqlite3_step(s) == SQLITE_ROW) push(out, s);
  if (sqlite3_finalize(s)) die(db, "step");
  free(p);
}
static int by_u64(const void *a, const void *b) { uint64_t x = *(uint64_t *)a, y = *(uint64_t *)b; return (x > y) - (x < y); }
static double pct(uint64_t *v, int n, double p) { int i = (int)(p * (n - 1) + .5); return v[i] / 1e6; }
