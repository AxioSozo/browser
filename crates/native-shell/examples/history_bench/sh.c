#include "common.h"
int main(int c, char **v) { sqlite3 *db = open_db(v[1]); FILE *f = fopen(v[2], "r"); static char b[1 << 16]; b[fread(b, 1, sizeof b - 1, f)] = 0;
  uint64_t t = cpu_ns(); run(db, b); printf("%s cpu %.1f s\n", v[2], (cpu_ns() - t) / 1e9); sqlite3_close(db); }
