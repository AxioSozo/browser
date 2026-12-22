#include "cand_b.h"
static uint64_t x = 88172645463325252ull; static unsigned R(unsigned n) { x ^= x << 13; x ^= x >> 7; x ^= x << 17; return (x >> 11) % n; }
static const char *H[] = {"a.test","www.a.test","docs.b.test","www.www.c.test","b","ab.test","WWW.d.test","xn--e1afmkfd.test","127.0.0.1:8080","[::1]:80","aa.example"};
static const char *P[] = {"","/","/a","/A/B","/%E6%9D%B1","/go?to=https://a.test/x","/web/http://www.b.test/ab","/r/https://b/https://www.ab.test/","/x://y","/100%_x","/\"q\"","/a?b=://","/WWW.a","/r?u=HTTPS://WWW.Ab.test","/aaaaaa","/abababab"};
static const char *T[] = {"","A","ab","Élan vital","élan","東京 タワー","ẞtraße","İstanbul","K elvin \xE2\x84\xAA","ςσΣ","a%b_c\\d","\"quoted\" title","https://www.a.test","   spaces  ","zz","Привет","😀 emoji a","ababab"};
static const char *N[] = {"a","b","ab","aba","a.t","www.","www.a","http","https://","https://www.","://","é","él","élan","É","東","東京","東京 タ","k","ß","i̇","ς","σ","%","_","\\","\"","\"q","a%b","_c\\","😀","😀 e","e","te","tes","test","example","docs.b.test/a","https://a.test/","//","/","b/http","ab.test/","www.www.c","127.","[::1]","zz","zzz","при","привет","x://y","s://b/","a?b=://"," a","ababab","//www.ab","://www"};
#define PICK(a) a[R(sizeof a / sizeof *a)]
int main(int c, char **v) { static char schema[1 << 16], base[1 << 14]; FILE *f = fopen(v[1], "r"); schema[fread(schema, 1, sizeof schema - 1, f)] = 0; f = fopen(v[2], "r"); base[fread(base, 1, sizeof base - 1, f)] = 0;
  sqlite3_config(SQLITE_CONFIG_URI, 1); int rounds = atoi(v[3]), per = atoi(v[4]), bad = 0; long checks = 0;
  for (int r = 0; r < rounds && bad < 5; r++) { sqlite3 *db; sqlite3_open(":memory:", &db); last.valid = 0; run(db, "PRAGMA recursive_triggers=OFF; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON"); run(db, base); run(db, schema);
    for (int step = 0; step < per; step++) { char u[600], q[2000]; sqlite3_stmt *s; int k = R(10);
      if (k < 6) { snprintf(u, sizeof u, "%s%s%s", R(5) ? "https://" : "http://", PICK(H), PICK(P)); if (R(3) == 0) snprintf(u + strlen(u), 40, "/%u", R(400));
        s = prep(db, "INSERT INTO places(url,title,visit_count,last_visit,frecency) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(url) DO UPDATE SET visit_count=visit_count+1, last_visit=max(last_visit,?4), frecency=?5"); sqlite3_bind_text(s, 1, u, -1, SQLITE_TRANSIENT); sqlite3_bind_text(s, 2, PICK(T), -1, SQLITE_STATIC); sqlite3_bind_int(s, 3, R(12) ? 1 : 0); sqlite3_bind_int(s, 4, R(6)); sqlite3_bind_double(s, 5, R(5) * 25.0); }
      else if (k < 8) { s = prep(db, "UPDATE places SET title=?1 WHERE id=(SELECT id FROM places ORDER BY id LIMIT 1 OFFSET ?2) AND title != ?1"); sqlite3_bind_text(s, 1, PICK(T), -1, SQLITE_STATIC); sqlite3_bind_int(s, 2, R(60)); }
      else if (k < 9) { s = prep(db, "DELETE FROM places WHERE id=(SELECT id FROM places ORDER BY id LIMIT 1 OFFSET ?1)"); sqlite3_bind_int(s, 1, R(60)); }
      else { s = prep(db, "UPDATE places SET frecency=?1 WHERE id % 7 = ?2"); sqlite3_bind_double(s, 1, R(5) * 25.0); sqlite3_bind_int(s, 2, R(7)); }
      if (sqlite3_step(s) != SQLITE_DONE) die(db, "op"); sqlite3_finalize(s);
      if (step % 5) continue;
      char full[2048], t[2048]; strcpy(full, PICK(N)); if (R(2)) strcat(full, PICK(N)); if (R(4) == 0) strcat(full, PICK(N)); int lim = 1 + R(12), at = 0, len = strlen(full), dir = 1, moves = 0;
      while (moves++ < 40) { // type it, sometimes go back, sometimes the history changes under the open bar
        if (dir > 0) { if (at >= len) { if (R(3)) break; dir = -1; continue; } at += u8n(full + at); } else { do at--; while (at > 0 && ((unsigned char)full[at] & 0xC0) == 0x80); if (at <= 0) break; if (R(3) == 0) dir = 1; }
        memcpy(t, full, at); t[at] = 0;
        if (R(8) == 0) { char w[300]; switch (R(4)) { case 0: snprintf(w, 300, "UPDATE places SET title = 'zz ab test %u' WHERE id %% 5 = %u", R(9), R(5)); break; case 1: snprintf(w, 300, "DELETE FROM places WHERE id %% 9 = %u", R(9)); break;
          case 2: snprintf(w, 300, "UPDATE places SET frecency = %u, last_visit = %u WHERE id %% 3 = %u", R(4) * 25, R(5), R(3)); break; default: snprintf(w, 300, "INSERT OR IGNORE INTO places(url, title, visit_count, last_visit, frecency) VALUES('https://ab.test/new%u', 'ab test', 1, 3, 75)", R(1000)); } run(db, w); }
        Rows A = {0}, B = {0}; baseline(db, t, lim, &A); candidate(db, t, lim, &B); checks++;
        if (!same(&A, &B)) { if (bad++ < 3) printf("DIFF round %d step %d '%s' lim %d: %d vs %d\n", r, step, t, lim, A.n, B.n); }
        clear_rows(&A); clear_rows(&B); } }
    sqlite3_close(db); }
  printf("%ld comparisons, %d different | walks %d, lookups %d, passes %d, reused %d\n", checks, bad, path_n[0], path_n[1], passes, reused); return bad != 0; }
