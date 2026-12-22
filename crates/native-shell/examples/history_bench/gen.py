"""Frozen synthetic fixture: browsing history (native-shell schema v1, verbatim) and typing trace.
gen.py <places> <visits-extra> <out.sqlite> ; gen.py trace <db> <trace.txt>
Nothing here comes from a real profile. Hosts are .test/.example only."""
import sys, random, sqlite3, os, json
SCHEMA = """
CREATE TABLE IF NOT EXISTS places (
  id INTEGER PRIMARY KEY,
  url TEXT NOT NULL UNIQUE,
  title TEXT NOT NULL DEFAULT '',
  visit_count INTEGER NOT NULL DEFAULT 0,
  typed_count INTEGER NOT NULL DEFAULT 0,
  last_visit INTEGER NOT NULL DEFAULT 0,
  frecency REAL NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS visits (
  id INTEGER PRIMARY KEY,
  place INTEGER NOT NULL REFERENCES places(id) ON DELETE CASCADE,
  at INTEGER NOT NULL,
  cause INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS visits_place_at ON visits(place, at);
CREATE INDEX IF NOT EXISTS visits_at ON visits(at);
CREATE INDEX IF NOT EXISTS places_frecency ON places(frecency);
"""
BONUS = "CASE cause WHEN 1 THEN 200 WHEN 2 THEN 120 WHEN 3 THEN 100 ELSE 25 END"
DAY = 86_400_000
NOW = 1_797_800_000_000  # fixed
COMMON = """de het een en van voor met naar over onder nieuw nieuws weer kaart route recept huis tuin fiets trein station boek boeken
winkel prijs korting zoeken vinden maken bouwen software server browser engine memory release notes issue pull request review commit
documentation guide tutorial how to fix error the and for with from your best open source rust python swift javascript design system
tokens layout grid color music video live stream sport voetbal uitslag stand agenda kalender foto album reis hotel vlucht bagage
bank rekening factuur btw aangifte formulier gemeente parkeren vergunning school les cursus examen vraag antwoord forum topic thread
question answer search result index home login account settings profile dashboard report status api reference changelog version
download install update linux macos windows kernel driver audio camera screen keyboard mouse battery power energy cpu gpu cache
database sqlite query table row column join insert delete select network socket http request response header cookie session""".split()
SYL = "ba be bi bo da de di do fa fe ga ge go ha he ka ke ko la le li lo ma me mi mo na ne no pa pe po ra re ri ro sa se si so ta te ti to va ve vi vo wa we za ze zo qua xi yu zy".split()
UNI = ["café", "Zürich", "東京", "München", "Élan", "naïve", "coöperatie", "Ærø", "Привет", "ideeën"]

def words(r):
    seen = list(dict.fromkeys(COMMON))
    have = set(seen)
    while len(seen) < 6000:
        w = "".join(r.choice(SYL) for _ in range(r.choice((2, 2, 3, 3, 4))))
        if w not in have:
            have.add(w); seen.append(w)
    head, tail = seen[:len(COMMON)], seen[len(COMMON):]
    r.shuffle(head)
    return head + tail

class Zipf:
    def __init__(self, r, n, s):
        import itertools
        self.r, self.cum = r, list(itertools.accumulate(1 / (i + 3) ** s for i in range(n)))
    def __call__(self):
        import bisect
        return bisect.bisect_left(self.cum, self.r.random() * self.cum[-1])

def gen(n, extra, out):
    r = random.Random(20261221)
    W = words(r); zw = Zipf(r, len(W), 0.95)
    hosts = []
    for i in range(7000):
        h = r.choice(W) + r.choice(("", "", "-")) + (r.choice(W) if r.random() < .7 else "")
        h = r.choice(("", "", "", "docs.", "app.", "m.", "blog.")) + h + r.choice((".test", ".example", ".nl.test", ".co.example"))
        hosts.append(("http://" if r.random() < .06 else "https://") + ("www." if r.random() < .4 else "") + h)
    hosts = list(dict.fromkeys(hosts)); zh = Zipf(r, len(hosts), 1.0)
    names = [h.split("//")[1].replace("www.", "").split(".")[-3 if ".nl." in h or ".co." in h else -2].title() for h in hosts]
    if os.path.exists(out): os.remove(out)
    c = sqlite3.connect(out); c.executescript("PRAGMA page_size=4096; PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA foreign_keys=OFF;" + SCHEMA)
    seen, rows, homes = set(), [], []
    span = 3 * 365 * DAY
    while len(rows) < n:
        i = len(rows); h = zh(); host = hosts[h]
        ws = [W[zw()] for _ in range(r.randint(2, 8))]
        if r.random() < .04: ws.insert(r.randint(0, len(ws)), r.choice(UNI))
        slug = "-".join(w for w in ws if w.isascii())
        k = r.random()
        if host not in seen: url = host + "/"; seen.add(host)
        elif k < .45: url = f"{host}/{W[zw()]}/{slug}"
        elif k < .65: url = f"{host}/{W[zw()]}/{r.randint(1, 99999)}/{slug}"
        elif k < .80: url = f"{host}/search?q={'+'.join(ws[:4]) if all(w.isascii() for w in ws[:4]) else slug}&page={r.randint(1, 40)}"
        elif k < .90: url = f"{host}/{r.getrandbits(64):016x}/{W[zw()].upper()}?utm_source={W[zw()]}&id={r.randint(1, 10**7)}#{W[zw()]}"
        elif k < .93: url = f"{host}/redirect?to=https%3A%2F%2F{hosts[zh()].split('//')[1]}%2F{slug}"
        elif k < .94: url = f"{host}/web/{r.randint(2015, 2026)}/{hosts[zh()]}/{slug}"
        else: url = f"{host}/{slug}/{r.randint(1, 10**6)}.html"
        if url in seen: continue
        seen.add(url)
        t = " ".join(w if r.random() < .6 else w.title() for w in ws)
        title = "" if r.random() < .03 else (t + r.choice((" - ", " | ", " · ")) + names[h] if r.random() < .85 else t)
        rows.append((i + 1, url, title, NOW - span + int(span * (i / n)) + r.randint(0, 3_600_000)))
    c.executemany("INSERT INTO places(id,url,title) VALUES(?,?,?)", ((a, b, t) for a, b, t, _ in rows))
    zp = Zipf(r, n, 0.9); perm = list(range(n)); r.shuffle(perm)
    def visits():
        for a, _, _, at in rows: yield (a, min(at, NOW - 1), r.choices((1, 2, 3, 4, 5), (8, 14, 62, 12, 4))[0])
        for _ in range(extra):
            a, _, _, at = rows[perm[zp()]]
            yield (a, at + int((NOW - at) * r.random()), r.choices((1, 2, 3, 4, 5), (20, 14, 52, 10, 4))[0])
    c.executemany("INSERT INTO visits(place,at,cause) VALUES(?,?,?)", visits())
    c.execute("""UPDATE places SET visit_count=(SELECT count(*) FROM visits WHERE place=places.id),
      typed_count=(SELECT count(*) FROM visits WHERE place=places.id AND cause=1), last_visit=(SELECT max(at) FROM visits WHERE place=places.id)""")
    # update_frecency's expression, verbatim, evaluated at each place's last visit (the shell computes it when a visit is written).
    c.execute(f"""UPDATE places SET frecency = visit_count * (SELECT coalesce(avg(bonus),0) FROM (
       SELECT (CASE WHEN places.last_visit - at <= 4*{DAY} THEN 100 WHEN places.last_visit - at <= 14*{DAY} THEN 70
         WHEN places.last_visit - at <= 31*{DAY} THEN 50 WHEN places.last_visit - at <= 90*{DAY} THEN 30 ELSE 10 END) * ({BONUS}) / 100.0 AS bonus
       FROM visits WHERE place = places.id ORDER BY at DESC LIMIT 10))""")
    c.execute("PRAGMA user_version=1"); c.commit(); c.execute("VACUUM"); c.close()

def trace(db, out):
    r = random.Random(77)
    c = sqlite3.connect(db); n = c.execute("SELECT count(*) FROM places").fetchone()[0]
    W = words(random.Random(20261221)); S = []
    def typed(kind, text): S.append((kind, text))
    def row(): return c.execute("SELECT url,title FROM places WHERE id=?", (r.randint(1, n),)).fetchone()
    top = [u for u, in c.execute("SELECT url FROM places ORDER BY frecency DESC LIMIT 400")]
    for _ in range(14):   # a host the user knows
        typed("host", r.choice(top).split("//")[1].replace("www.", "").split("/")[0])
    for _ in range(8):    # host and path
        typed("path", row()[0].split("//")[1].replace("www.", "")[:30])
    for _ in range(12):   # words remembered from a title
        t = [w for w in row()[1].split() if w.isalpha()][1:4]
        typed("title", " ".join(t) or "nieuws")
    for _ in range(14):   # a search that is in no history
        typed("search", " ".join(r.sample(W[:120], 2) + [r.choice(("waarom", "hoezo", "quickly", "zonder", "tussen"))] + r.sample(W[:120], 1)))
    for _ in range(4):    # typo in a known host
        h = r.choice(top).split("//")[1].replace("www.", "").split("/")[0]; k = r.randint(2, 5)
        typed("typo", h[:k] + "x" + h[k:k + 6])
    for t in ("東京", "Élan", "ideeën", "100%_x", "a\\b", "qz", "jj", "://", "http", "https://www."): typed("edge", t)
    r.shuffle(S)
    with open(out, "w") as f:
        for kind, text in S:
            typed_text = [text[:i] for i in range(1, len(text) + 1)]
            if r.random() < .25: typed_text += [text[:i] for i in range(len(text) - 1, max(len(text) - 5, 0), -1)]  # backspaces
            f.write(f"#{kind}\n")
            for t in typed_text:
                t = t.strip().lower()   # what History::suggest does first
                if t: f.write(t + "\n")
if __name__ == "__main__":
    trace(sys.argv[2], sys.argv[3]) if sys.argv[1] == "trace" else gen(int(sys.argv[1]), int(sys.argv[2]), sys.argv[3])
