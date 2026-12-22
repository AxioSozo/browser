#include "common.h"
#include <sys/stat.h>
// The write path of history.rs (record, set_title, clear_range), statement for statement, on a copy of the 200k file.
static sqlite3_stmt *P(sqlite3 *db, const char *q) { sqlite3_stmt *s; if (sqlite3_prepare_v2(db, q, -1, &s, 0)) die(db, q); return s; }
#define DONE(s) { int rc = sqlite3_step(s); if (rc != SQLITE_DONE && rc != SQLITE_ROW) die(db, "step"); sqlite3_finalize(s); }
static void record(sqlite3 *db, const char *url, int64_t at) { run(db, "BEGIN"); sqlite3_stmt *s = P(db, "INSERT INTO places (url, visit_count, typed_count, last_visit) VALUES (?1, 1, ?2, ?3) ON CONFLICT(url) DO UPDATE SET visit_count = visit_count + 1, typed_count = typed_count + ?2, last_visit = max(last_visit, ?3)");
  sqlite3_bind_text(s, 1, url, -1, SQLITE_TRANSIENT); sqlite3_bind_int(s, 2, 0); sqlite3_bind_int64(s, 3, at); DONE(s)
  s = P(db, "SELECT id FROM places WHERE url = ?1"); sqlite3_bind_text(s, 1, url, -1, SQLITE_TRANSIENT); if (sqlite3_step(s) != SQLITE_ROW) die(db, "id"); int64_t id = sqlite3_column_int64(s, 0); sqlite3_finalize(s);
  s = P(db, "INSERT INTO visits (place, at, cause) VALUES (?1, ?2, 3)"); sqlite3_bind_int64(s, 1, id); sqlite3_bind_int64(s, 2, at); DONE(s)
  s = P(db, "UPDATE places SET frecency = visit_count * (SELECT coalesce(avg(bonus), 0) FROM (SELECT (CASE WHEN ?2 - at <= 4 * ?3 THEN 100 WHEN ?2 - at <= 14 * ?3 THEN 70 WHEN ?2 - at <= 31 * ?3 THEN 50 WHEN ?2 - at <= 90 * ?3 THEN 30 ELSE 10 END) * (CASE cause WHEN 1 THEN 200 WHEN 2 THEN 120 WHEN 3 THEN 100 ELSE 25 END) / 100.0 AS bonus FROM visits WHERE place = ?1 ORDER BY at DESC LIMIT 10)) WHERE id = ?1");
  sqlite3_bind_int64(s, 1, id); sqlite3_bind_int64(s, 2, at); sqlite3_bind_int64(s, 3, 86400000); DONE(s) run(db, "COMMIT"); }
static void title(sqlite3 *db, const char *url, const char *t) { sqlite3_stmt *s = P(db, "UPDATE places SET title = ?2 WHERE url = ?1 AND title != ?2"); sqlite3_bind_text(s, 1, url, -1, SQLITE_TRANSIENT); sqlite3_bind_text(s, 2, t, -1, SQLITE_TRANSIENT); DONE(s) }
int main(int c, char **v) { sqlite3 *db = open_db(v[1]); int N = 1000; static uint64_t a[3][2000]; char u[300], t[300]; int64_t now = 1797800000000;
  static char *old[1000]; sqlite3_stmt *s = P(db, "SELECT url FROM places WHERE id % 199 = 7 LIMIT 1000"); for (int i = 0; i < N && sqlite3_step(s) == SQLITE_ROW; i++) old[i] = strdup((char *)sqlite3_column_text(s, 0)); sqlite3_finalize(s);
  int w0, w1, h; sqlite3_db_status(db, SQLITE_DBSTATUS_CACHE_WRITE, &w0, &h, 0);
  for (int i = 0; i < N; i++) { snprintf(u, 300, "https://docs.nieuwe-site%d.example/gids/%d/hoe-maak-je-een-goede-index-%d", i % 90, i * 7919, i); snprintf(t, 300, "Hoe maak je een goede index %d - Nieuwe Site %d", i, i % 90);
    uint64_t x = cpu_ns(); record(db, u, now + i * 1000); a[0][i] = cpu_ns() - x; x = cpu_ns(); title(db, u, t); a[1][i] = cpu_ns() - x; }
  sqlite3_db_status(db, SQLITE_DBSTATUS_CACHE_WRITE, &w1, &h, 0); double pages = (w1 - w0) / (double)N;
  for (int i = 0; i < N; i++) { uint64_t x = cpu_ns(); record(db, old[i], now + (N + i) * 1000); a[2][i] = cpu_ns() - x; }
  const char *nm[] = {"new page", "its title", "revisit"}; for (int k = 0; k < 3; k++) { qsort(a[k], N, 8, by_u64); printf("  %-10s cpu ms p50 %.3f p99 %.3f max %.3f\n", nm[k], pct(a[k], N, .5), pct(a[k], N, .99), pct(a[k], N, 1)); }
  printf("  pages written per new page+title %.1f\n", pages);
  for (int i = 0; i < N; i++) { snprintf(u, 300, "https://docs.nieuwe-site%d.example/gids/%d/hoe-maak-je-een-goede-index-%d", i % 90, i * 7919, i); snprintf(t, 300, "(%d) Hoe maak je een goede index %d - Nieuwe Site %d", i % 9 + 1, i, i % 90); uint64_t x = cpu_ns(); title(db, u, t); a[0][i] = cpu_ns() - x; }
  qsort(a[0], N, 8, by_u64); printf("  %-10s cpu ms p50 %.3f p99 %.3f max %.3f\n", "new title", pct(a[0], N, .5), pct(a[0], N, .99), pct(a[0], N, 1));
  int indexed = sqlite3_table_column_metadata(db, 0, "places_indexed", 0, 0, 0, 0, 0, 0) == SQLITE_OK; uint64_t x = cpu_ns();
  run(db, "BEGIN"); if (indexed) run(db, "UPDATE places_indexed SET upto = -1; INSERT INTO places_url(places_url) VALUES('delete-all'); INSERT INTO places_title(places_title) VALUES('delete-all');");
  run(db, "CREATE TEMP TABLE gone AS SELECT DISTINCT place AS id FROM visits WHERE at >= 1797800000000; DELETE FROM visits WHERE at >= 1797800000000; DELETE FROM places WHERE id IN gone AND NOT EXISTS(SELECT 1 FROM visits WHERE place = places.id); COMMIT; PRAGMA wal_checkpoint(TRUNCATE);"); printf("  clear the last hour (1,000 places) %.1f ms\n", (cpu_ns() - x) / 1e6);
  if (indexed) { static uint64_t b[4000]; int n = 0; uint64_t sum = 0; for (;;) { x = cpu_ns(); int before = sqlite3_total_changes(db); run(db, "BEGIN; CREATE TEMP TABLE IF NOT EXISTS step(id INTEGER PRIMARY KEY); DELETE FROM step; INSERT INTO step SELECT id FROM places WHERE id > (SELECT upto FROM places_indexed) ORDER BY id LIMIT 100;"
      "INSERT INTO places_url(rowid, t) SELECT id, lower(url) || char(3, 3) FROM places WHERE id IN step; INSERT INTO places_title(rowid, t) SELECT id, lower(title) || char(3, 3) FROM places WHERE id IN step; UPDATE places_indexed SET upto = coalesce((SELECT max(id) FROM step), 9223372036854775807); COMMIT;"); b[n] = cpu_ns() - x; sum += b[n++];
      sqlite3_stmt *s = P(db, "SELECT upto = 9223372036854775807 FROM places_indexed"); sqlite3_step(s); int d = sqlite3_column_int(s, 0); sqlite3_finalize(s); if (d) break; }
    qsort(b, n, 8, by_u64); printf("  rebuild in %d steps of 100: total %.2f s, step p50 %.2f p99 %.2f max %.2f ms\n", n, sum / 1e9, pct(b, n, .5), pct(b, n, .99), pct(b, n, 1)); }
  sqlite3_close(db); }
