#include "cand_b.h"
int main(int argc, char **v) { // ab <baseline db> <candidate db> <trace> <out.tsv> : paired, order alternates per key
  count_heap(); sqlite3 *A = open_db(v[1]), *B = open_db(v[2]); FILE *f = fopen(v[3], "r"), *o = fopen(v[4], "w"); char line[70000], kind[32] = ""; int solo = argc > 5;
  static uint64_t c[2][8192], w[2][8192], a[2][8192]; int n = 0, bad = 0, hit, m0, m1; uint64_t tc[2] = {0}, th[2] = {0};
  while (fgets(line, sizeof line, f)) { line[strcspn(line, "\n")] = 0; if (*line == '#') { snprintf(kind, 32, "%s", line + 1); continue; }
    Rows r[2] = {0}; int miss[2];
    for (int k = 0; k < 2; k++) { int i = k ^ (n & 1); if (solo && !i) continue; sqlite3 *db = i ? B : A; sqlite3_db_status(db, SQLITE_DBSTATUS_CACHE_MISS, &m0, &hit, 0);
      uint64_t a0 = n_alloc, b0 = b_alloc, w0 = wall_ns(), c0 = cpu_ns(); (i ? candidate : baseline)(db, line, 6, &r[i]);
      c[i][n] = cpu_ns() - c0; w[i][n] = wall_ns() - w0; a[i][n] = n_alloc - a0; tc[i] += c[i][n]; th[i] += b_alloc - b0; sqlite3_db_status(db, SQLITE_DBSTATUS_CACHE_MISS, &m1, &hit, 0); miss[i] = m1 - m0; }
    int ok = solo || same(&r[0], &r[1]); if (!ok && bad++ < 8) { printf("DIFF '%s' %d vs %d rows\n", line, r[0].n, r[1].n); for (int i = 0; i < r[0].n || i < r[1].n; i++) { const char *x = i < r[0].n ? r[0].r[i].url : "-", *y = i < r[1].n ? r[1].r[i].url : "-"; if (strcmp(x, y)) { printf("  @%d\n   A %s\n   B %s\n", i, x, y); break; } } }
    fprintf(o, "%s\t%s\t%llu\t%llu\t%llu\t%llu\t%d\t%d\t%d\n", kind, line, c[0][n], c[1][n], a[0][n], a[1][n], miss[0], miss[1], r[1].n); clear_rows(&r[0]); clear_rows(&r[1]); n++; }
  for (int i = solo; i < 2; i++) { qsort(c[i], n, 8, by_u64); qsort(w[i], n, 8, by_u64); qsort(a[i], n, 8, by_u64);
    printf("%s cpu ms p50 %.3f p90 %.3f p99 %.3f max %.3f | wall p50 %.3f p99 %.3f | allocs p50 %llu p99 %llu max %llu | total cpu %.3f s, heap %.1f MB\n", i ? "candidate" : "baseline ", pct(c[i], n, .5), pct(c[i], n, .9), pct(c[i], n, .99), pct(c[i], n, 1), pct(w[i], n, .5), pct(w[i], n, .99), a[i][n / 2], a[i][(int)(.99 * n)], a[i][n - 1], tc[i] / 1e9, th[i] / 1e6); }
  printf("keys %d, different answers %d | rank walks %d, lookups %d, full scans %d\n", n, bad, path_n[0], path_n[1], path_n[2]); printf("full passes %d, sets reused %d\n", passes, reused); return bad != 0; }
