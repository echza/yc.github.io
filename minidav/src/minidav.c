/*
 * minidav - a very small CalDAV + CardDAV server for OpenWrt routers.
 *
 * One process, one poll() loop, plain files on disk, no libraries besides libc.
 *
 *   <data>/<user>/<collection>/<item>.ics|.vcf   exactly as the client sent it
 *   <data>/<user>/<collection>/.props            type, name, colour, ...
 *   <data>/<user>/<collection>/.log              change log behind sync tokens
 *
 * SPDX-License-Identifier: MIT
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <crypt.h>
#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#define VERSION "0.1.0"
#define MAX_CONN 24
#define MAX_LISTEN 4
#define MAX_HEAD (16 * 1024)
#define MAX_HDRS 64
#define MAX_BODY (4 * 1024 * 1024)
#define MAX_REPLY (24 * 1024 * 1024)
#define MAX_LOG (96 * 1024)
#define MAX_NAME 200
#define MAX_PROPS 64
#define DRAIN_MAX (64 * 1024)
#define IDLE_SECS 60
#define LINGER_SECS 3
#define FAIL_MAX 5
#define FAIL_SECS 60

#define NS_D "DAV:"
#define NS_C "urn:ietf:params:xml:ns:caldav"
#define NS_R "urn:ietf:params:xml:ns:carddav"
#define NS_S "http://calendarserver.org/ns/"
#define XMLNS " xmlns:D=\"DAV:\" xmlns:C=\"" NS_C "\" xmlns:R=\"" NS_R "\" xmlns:S=\"" NS_S "\""

static const char *g_data, *g_users;
static int g_verbose;

/* ------------------------------------------------------------ buffers */

typedef struct {
	char *p;
	size_t n, cap;
	int bad; /* out of memory or over MAX_REPLY: the reply becomes a 507 */
} Buf;

static void put(Buf *b, const void *s, size_t n)
{
	if (b->bad)
		return;
	if (n > MAX_REPLY - b->n) {
		b->bad = 1;
		return;
	}
	if (b->n + n + 1 > b->cap) {
		size_t cap = b->cap ? b->cap : 512;
		while (cap < b->n + n + 1)
			cap += cap / 2;
		char *p = realloc(b->p, cap);
		if (!p) {
			b->bad = 1;
			return;
		}
		b->p = p;
		b->cap = cap;
	}
	if (n)
		memcpy(b->p + b->n, s, n);
	b->n += n;
	b->p[b->n] = 0;
}

static void puts_(Buf *b, const char *s) { put(b, s, strlen(s)); }

__attribute__((format(printf, 2, 3))) static void putf(Buf *b, const char *fmt, ...)
{
	char tmp[1024];
	va_list ap;
	va_start(ap, fmt);
	int n = vsnprintf(tmp, sizeof tmp, fmt, ap);
	va_end(ap);
	if (n < 0 || (size_t)n >= sizeof tmp)
		b->bad = 1;
	else
		put(b, tmp, (size_t)n);
}

/* XML-escape. CR must survive the parser's newline normalisation, and most
 * control characters cannot appear in XML 1.0 at all, so they are dropped. */
static void putx(Buf *b, const char *s, size_t n)
{
	size_t from = 0;
	for (size_t i = 0; i < n; i++) {
		unsigned char c = (unsigned char)s[i];
		const char *r = NULL;
		if (c == '&')
			r = "&amp;";
		else if (c == '<')
			r = "&lt;";
		else if (c == '>')
			r = "&gt;";
		else if (c == '"')
			r = "&quot;";
		else if (c == '\r')
			r = "&#13;";
		else if (c < 32 && c != '\n' && c != '\t')
			r = "";
		if (r) {
			put(b, s + from, i - from);
			puts_(b, r);
			from = i + 1;
		}
	}
	put(b, s + from, n - from);
}

static void puturl(Buf *b, const char *s)
{
	for (; *s; s++) {
		unsigned char c = (unsigned char)*s;
		if (isalnum(c) || strchr("-._~@", c))
			put(b, s, 1);
		else
			putf(b, "%%%02X", c);
	}
}

/* Percent-decodes [s, s+n) into out. Rejects NUL and overlong results. */
static int urldec(const char *s, size_t n, char *out, size_t cap)
{
	size_t o = 0;
	for (size_t i = 0; i < n; i++) {
		int c = (unsigned char)s[i];
		if (c == '%') {
			if (i + 2 >= n || !isxdigit((unsigned char)s[i + 1]) || !isxdigit((unsigned char)s[i + 2]))
				return -1;
			char h[3] = {s[i + 1], s[i + 2], 0};
			c = (int)strtol(h, NULL, 16);
			i += 2;
		}
		if (!c || o + 1 >= cap)
			return -1;
		out[o++] = (char)c;
	}
	out[o] = 0;
	return 0;
}

static int utf8_ok(const char *str, size_t n)
{
	const unsigned char *s = (const unsigned char *)str;
	for (size_t i = 0; i < n;) {
		unsigned c = s[i];
		size_t k;
		uint32_t v;
		if (c < 0x80) {
			if (!c)
				return 0;
			i++;
			continue;
		}
		if (c >= 0xC2 && c <= 0xDF)
			k = 1, v = c & 31;
		else if (c >= 0xE0 && c <= 0xEF)
			k = 2, v = c & 15;
		else if (c >= 0xF0 && c <= 0xF4)
			k = 3, v = c & 7;
		else
			return 0;
		if (n - i <= k)
			return 0;
		for (size_t j = 1; j <= k; j++) {
			if ((s[i + j] & 0xC0) != 0x80)
				return 0;
			v = v << 6 | (s[i + j] & 63u);
		}
		if ((k == 2 && v < 0x800) || (k == 3 && (v < 0x10000 || v > 0x10FFFF)) ||
		    (v >= 0xD800 && v <= 0xDFFF) || v == 0xFFFE || v == 0xFFFF)
			return 0;
		i += k + 1;
	}
	return 1;
}

/* A path segment that may become a file name. */
static int name_ok(const char *s)
{
	size_t n = strlen(s);
	if (!n || n > MAX_NAME || *s == '.' || !utf8_ok(s, n))
		return 0;
	for (; *s; s++)
		if ((unsigned char)*s < 32 || *s == 127 || *s == '/' || *s == '\\')
			return 0;
	return 1;
}

/* ------------------------------------------------------------ XML in */

typedef struct Attr {
	const char *name, *val;
	struct Attr *next;
} Attr;

typedef struct Node {
	const char *ns, *name;
	char *text; /* direct character data, never NULL */
	size_t tlen;
	Attr *attrs;
	struct Node *kid, *last, *next;
} Node;

typedef struct Chunk {
	struct Chunk *next;
} Chunk;

typedef struct {
	Chunk *chunks;
	char *cur;
	size_t left, total;
	const char *p, *end;
} Xml;

typedef struct Scope {
	const char *prefix, *uri;
	struct Scope *up;
} Scope;

/* Memory for one parse; bounded so a small body cannot blow up. */
static void *xalloc(Xml *x, size_t n)
{
	n = (n + 7) & ~(size_t)7;
	if (n > x->left) {
		size_t want = n > 4000 ? n : 4000;
		x->total += want;
		if (x->total > 8 * MAX_BODY)
			return NULL;
		Chunk *c = malloc(sizeof(Chunk) + 8 + want);
		if (!c)
			return NULL;
		c->next = x->chunks;
		x->chunks = c;
		x->cur = (char *)(((uintptr_t)(c + 1) + 7) & ~(uintptr_t)7);
		x->left = want;
	}
	void *r = x->cur;
	x->cur += n;
	x->left -= n;
	return memset(r, 0, n);
}

static void xfree(Xml *x)
{
	while (x->chunks) {
		Chunk *c = x->chunks;
		x->chunks = c->next;
		free(c);
	}
}

static char *xdup(Xml *x, const char *s, size_t n)
{
	char *r = xalloc(x, n + 1);
	if (r)
		memcpy(r, s, n);
	return r;
}

/* Copies text and resolves the predefined and numeric entities. */
static char *xtext(Xml *x, const char *s, size_t n, size_t *out)
{
	static const struct {
		const char *n;
		char c;
	} ent[] = {{"lt;", '<'}, {"gt;", '>'}, {"amp;", '&'}, {"quot;", '"'}, {"apos;", '\''}};
	char *r = xalloc(x, n + 1);
	size_t o = 0;
	if (!r)
		return NULL;
	for (size_t i = 0; i < n; i++) {
		if (s[i] != '&') {
			r[o++] = s[i];
			continue;
		}
		size_t left = n - i - 1, k;
		const char *e = s + i + 1;
		if (left && *e == '#') {
			int base = 10;
			uint32_t v = 0;
			k = 1;
			if (k < left && e[k] == 'x')
				base = 16, k++;
			size_t start = k;
			for (; k < left && e[k] != ';'; k++) {
				int c = (unsigned char)e[k];
				if (base == 16 ? !isxdigit(c) : !isdigit(c))
					return NULL;
				v = v * (uint32_t)base + (uint32_t)(isdigit(c) ? c - '0' : (c | 32) - 'a' + 10);
				if (v > 0x10FFFF)
					return NULL;
			}
			if (k == start || k >= left || !v || (v >= 0xD800 && v <= 0xDFFF))
				return NULL;
			/* UTF-8 is never longer than the reference it replaces */
			if (v < 0x80) {
				r[o++] = (char)v;
			} else if (v < 0x800) {
				r[o++] = (char)(0xC0 | v >> 6);
				r[o++] = (char)(0x80 | (v & 63));
			} else if (v < 0x10000) {
				r[o++] = (char)(0xE0 | v >> 12);
				r[o++] = (char)(0x80 | (v >> 6 & 63));
				r[o++] = (char)(0x80 | (v & 63));
			} else {
				r[o++] = (char)(0xF0 | v >> 18);
				r[o++] = (char)(0x80 | (v >> 12 & 63));
				r[o++] = (char)(0x80 | (v >> 6 & 63));
				r[o++] = (char)(0x80 | (v & 63));
			}
			i += k + 1;
			continue;
		}
		for (k = 0; k < sizeof ent / sizeof *ent; k++) {
			size_t l = strlen(ent[k].n);
			if (left >= l && !memcmp(e, ent[k].n, l)) {
				r[o++] = ent[k].c;
				i += l;
				break;
			}
		}
		if (k == sizeof ent / sizeof *ent)
			return NULL;
	}
	r[o] = 0;
	*out = o;
	return r;
}

static int xsp(int c) { return c == ' ' || c == '\t' || c == '\r' || c == '\n'; }

static void xskip(Xml *x)
{
	while (x->p < x->end && xsp(*x->p))
		x->p++;
}

static int xlit(Xml *x, const char *s)
{
	size_t n = strlen(s);
	if ((size_t)(x->end - x->p) < n || memcmp(x->p, s, n))
		return 0;
	x->p += n;
	return 1;
}

static const char *xuntil(Xml *x, const char *s)
{
	size_t n = strlen(s);
	const char *q = memmem(x->p, (size_t)(x->end - x->p), s, n), *start = x->p;
	if (!q)
		return NULL;
	x->p = q + n;
	return start;
}

static char *xname(Xml *x)
{
	const char *s = x->p;
	while (x->p < x->end && !xsp(*x->p) && !strchr("/>=<\"'&", *x->p))
		x->p++;
	return x->p == s ? NULL : xdup(x, s, (size_t)(x->p - s));
}

static const char *xlookup(const Scope *sc, const char *prefix)
{
	for (; sc; sc = sc->up)
		if (!strcmp(sc->prefix, prefix))
			return sc->uri;
	return *prefix ? NULL : "";
}

static int xaddtext(Xml *x, Node *n, const char *s, size_t len)
{
	if (!n->tlen) {
		n->text = (char *)s;
		n->tlen = len;
		return 0;
	}
	char *t = xalloc(x, n->tlen + len + 1);
	if (!t)
		return -1;
	memcpy(t, n->text, n->tlen);
	memcpy(t + n->tlen, s, len);
	n->text = t;
	n->tlen += len;
	return 0;
}

/* Skips comments and processing instructions; anything with "<!" that is not
 * a comment (DOCTYPE, so also entity definitions) is refused. */
static int xmisc(Xml *x)
{
	for (;;) {
		if (xlit(x, "<!--")) {
			if (!xuntil(x, "-->"))
				return -1;
		} else if (xlit(x, "<?")) {
			if (!xuntil(x, "?>"))
				return -1;
		} else {
			return 0;
		}
		xskip(x);
	}
}

static Node *xelem(Xml *x, const Scope *sc, int depth)
{
	Node *n = xalloc(x, sizeof *n);
	char *q;
	if (!n || depth > 32 || !xlit(x, "<") || !(q = xname(x)))
		return NULL;
	n->text = (char *)"";
	for (;;) {
		xskip(x);
		if (x->p >= x->end)
			return NULL;
		if (*x->p == '/' || *x->p == '>')
			break;
		char *an = xname(x), *av;
		size_t vl;
		xskip(x);
		if (!an || !xlit(x, "="))
			return NULL;
		xskip(x);
		const char *quote = xlit(x, "\"") ? "\"" : xlit(x, "'") ? "'" : NULL;
		const char *s = quote ? xuntil(x, quote) : NULL;
		if (!s || !(av = xtext(x, s, (size_t)(x->p - 1 - s), &vl)))
			return NULL;
		if (!strncmp(an, "xmlns", 5) && (!an[5] || an[5] == ':')) {
			Scope *ns = xalloc(x, sizeof *ns);
			if (!ns)
				return NULL;
			ns->prefix = an[5] ? an + 6 : "";
			ns->uri = av;
			ns->up = (Scope *)sc;
			sc = ns;
		} else {
			Attr *a = xalloc(x, sizeof *a);
			if (!a)
				return NULL;
			a->name = an;
			a->val = av;
			a->next = n->attrs;
			n->attrs = a;
		}
	}
	size_t qlen = strlen(q);
	char *colon = strchr(q, ':');
	const char *prefix = "";
	n->name = q;
	if (colon) {
		char *pf = xdup(x, q, (size_t)(colon - q));
		if (!pf)
			return NULL;
		prefix = pf;
		n->name = colon + 1;
	}
	if (!*n->name || strchr(n->name, ':') || !(n->ns = xlookup(sc, prefix)))
		return NULL;
	if (xlit(x, "/>"))
		return n;
	if (!xlit(x, ">"))
		return NULL;
	for (;;) {
		const char *s = x->p;
		while (x->p < x->end && *x->p != '<')
			x->p++;
		if (x->p >= x->end)
			return NULL;
		if (x->p > s) {
			size_t l;
			char *t = xtext(x, s, (size_t)(x->p - s), &l);
			if (!t || xaddtext(x, n, t, l))
				return NULL;
		}
		if (xlit(x, "</")) {
			if ((size_t)(x->end - x->p) < qlen || memcmp(x->p, q, qlen))
				return NULL;
			x->p += qlen;
			xskip(x);
			return xlit(x, ">") ? n : NULL;
		}
		if (xlit(x, "<![CDATA[")) {
			s = xuntil(x, "]]>");
			if (!s)
				return NULL;
			size_t l = (size_t)(x->p - 3 - s);
			char *t = xdup(x, s, l);
			if (!t || xaddtext(x, n, t, l))
				return NULL;
		} else if (xlit(x, "<!--")) {
			if (!xuntil(x, "-->"))
				return NULL;
		} else if (xlit(x, "<?")) {
			if (!xuntil(x, "?>"))
				return NULL;
		} else {
			Node *k = xelem(x, sc, depth + 1);
			if (!k)
				return NULL;
			if (n->last)
				n->last->next = k;
			else
				n->kid = k;
			n->last = k;
		}
	}
}

static Node *xparse(Xml *x, const char *s, size_t n)
{
	memset(x, 0, sizeof *x);
	x->p = s;
	x->end = s + n;
	if (!utf8_ok(s, n))
		return NULL;
	xlit(x, "\xEF\xBB\xBF");
	xskip(x);
	if (xmisc(x))
		return NULL;
	Node *r = xelem(x, NULL, 0);
	if (!r)
		return NULL;
	xskip(x);
	return xmisc(x) || x->p != x->end ? NULL : r;
}

static int is(const Node *n, const char *ns, const char *name)
{
	return !strcmp(n->name, name) && !strcmp(n->ns, ns);
}

static Node *kid(const Node *n, const char *ns, const char *name)
{
	Node *k = n ? n->kid : NULL;
	while (k && !is(k, ns, name))
		k = k->next;
	return k;
}

static const char *attr(const Node *n, const char *name, const char *def)
{
	for (Attr *a = n->attrs; a; a = a->next)
		if (!strcmp(a->name, name))
			return a->val;
	return def;
}

/* ------------------------------------------------------------ files */

typedef char Path[PATH_MAX];

static int mkpath(char *out, const char *user, const char *coll, const char *item)
{
	int n = snprintf(out, PATH_MAX, "%s/%s%s%s%s%s", g_data, user, coll ? "/" : "", coll ? coll : "",
			 item ? "/" : "", item ? item : "");
	return n < 0 || n >= PATH_MAX ? -1 : 0;
}

static char *slurp(const char *path, size_t *len)
{
	struct stat st;
	int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
	if (fd < 0)
		return NULL;
	char *p = NULL;
	if (!fstat(fd, &st) && S_ISREG(st.st_mode) && st.st_size < MAX_REPLY && (p = malloc((size_t)st.st_size + 1))) {
		size_t n = 0;
		while (n < (size_t)st.st_size) {
			ssize_t r = read(fd, p + n, (size_t)st.st_size - n);
			if (r < 0 && errno == EINTR)
				continue;
			if (r <= 0)
				break;
			n += (size_t)r;
		}
		p[n] = 0;
		*len = n;
	}
	close(fd);
	return p;
}

static int write_all(int fd, const char *p, size_t n)
{
	while (n) {
		ssize_t r = write(fd, p, n);
		if (r < 0 && errno == EINTR)
			continue;
		if (r <= 0)
			return -1;
		p += r;
		n -= (size_t)r;
	}
	return 0;
}

static void sync_dir(const char *path)
{
	int fd = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
	if (fd >= 0) {
		fsync(fd);
		close(fd);
	}
}

/* Replaces dir/name with the new content, or leaves the old file untouched. */
static int store(const char *dir, const char *name, const char *p, size_t n)
{
	Path tmp, dst;
	if (snprintf(tmp, sizeof tmp, "%s/.tmp", dir) >= PATH_MAX ||
	    snprintf(dst, sizeof dst, "%s/%s", dir, name) >= PATH_MAX)
		return -1;
	int fd = open(tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_NOFOLLOW, 0600);
	if (fd < 0)
		return -1;
	int bad = write_all(fd, p, n) || fsync(fd);
	bad |= close(fd);
	if (bad || rename(tmp, dst)) {
		unlink(tmp);
		return -1;
	}
	sync_dir(dir);
	return 0;
}

static void random_hex(char *out, size_t bytes)
{
	unsigned char r[32] = {0};
	int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
	if (fd < 0 || read(fd, r, bytes) != (ssize_t)bytes) {
		perror("minidav: /dev/urandom");
		exit(1);
	}
	close(fd);
	for (size_t i = 0; i < bytes; i++)
		sprintf(out + 2 * i, "%02x", r[i]);
}

/* ------------------------------------------------------------ collections */

typedef struct {
	char *raw; /* owns the strings below */
	struct {
		char *ns, *name, *val;
	} e[MAX_PROPS];
	int n;
} Props;

/* .props holds one "ns<TAB>name<TAB>value" per line; \t \n \r \\ are escaped */
static void props_load(Props *p, const char *dir)
{
	Path f;
	size_t n;
	memset(p, 0, sizeof *p);
	if (snprintf(f, sizeof f, "%s/.props", dir) >= PATH_MAX || !(p->raw = slurp(f, &n)))
		return;
	char *save, *line = strtok_r(p->raw, "\n", &save);
	for (; line && p->n < MAX_PROPS; line = strtok_r(NULL, "\n", &save)) {
		char *a = strchr(line, '\t'), *b = a ? strchr(a + 1, '\t') : NULL;
		if (!b)
			continue;
		*a = *b = 0;
		char *o = b + 1;
		for (char *s = b + 1; *s; s++) {
			if (*s == '\\' && s[1]) {
				s++;
				*o++ = *s == 'n' ? '\n' : *s == 't' ? '\t' : *s == 'r' ? '\r' : *s;
			} else {
				*o++ = *s;
			}
		}
		*o = 0;
		p->e[p->n].ns = line;
		p->e[p->n].name = a + 1;
		p->e[p->n++].val = b + 1;
	}
}

static void props_free(Props *p)
{
	free(p->raw);
	p->raw = NULL;
	p->n = 0;
}

static const char *props_get(const Props *p, const char *ns, const char *name)
{
	for (int i = 0; i < p->n; i++)
		if (!strcmp(p->e[i].name, name) && !strcmp(p->e[i].ns, ns))
			return p->e[i].val;
	return NULL;
}

/* val == NULL removes. The strings must outlive p. */
static int props_set(Props *p, const char *ns, const char *name, const char *val)
{
	int i = 0;
	while (i < p->n && (strcmp(p->e[i].name, name) || strcmp(p->e[i].ns, ns)))
		i++;
	if (!val) {
		if (i < p->n)
			p->e[i] = p->e[--p->n];
		return 0;
	}
	if (i == MAX_PROPS)
		return -1;
	if (i == p->n)
		p->n++;
	p->e[i].ns = (char *)ns;
	p->e[i].name = (char *)name;
	p->e[i].val = (char *)val;
	return 0;
}

static int props_save(const Props *p, const char *dir)
{
	Buf b = {0};
	for (int i = 0; i < p->n; i++) {
		puts_(&b, p->e[i].ns);
		puts_(&b, "\t");
		puts_(&b, p->e[i].name);
		puts_(&b, "\t");
		for (const char *s = p->e[i].val; *s; s++) {
			if (*s == '\n')
				puts_(&b, "\\n");
			else if (*s == '\t')
				puts_(&b, "\\t");
			else if (*s == '\r')
				puts_(&b, "\\r");
			else if (*s == '\\')
				puts_(&b, "\\\\");
			else
				put(&b, s, 1);
		}
		puts_(&b, "\n");
	}
	int r = b.bad ? -1 : store(dir, ".props", b.p ? b.p : "", b.n);
	free(b.p);
	return r;
}

static int is_card(const Props *p)
{
	const char *t = props_get(p, "", "type");
	return t && !strcmp(t, "addressbook");
}

/*
 * Change log: a header "<random id> <base>\n", then one item name per line.
 * Line k (from 0) is change number base+k+1. A sync token is "<id>-<number>".
 * A name is logged before its file changes, so a crash can only cause a
 * needless re-check of an item, never a missed one.
 */
typedef struct {
	char id[17];
	unsigned long base, seq;
	char *raw, *lines; /* lines: text after the header */
} Log;

static int log_create(const char *dir, const char *id, unsigned long base, const char *lines)
{
	Buf b = {0};
	putf(&b, "%s %lu\n", id, base);
	puts_(&b, lines);
	int r = b.bad ? -1 : store(dir, ".log", b.p, b.n);
	free(b.p);
	return r;
}

static int log_load(Log *l, const char *dir)
{
	Path f;
	size_t n;
	memset(l, 0, sizeof *l);
	if (snprintf(f, sizeof f, "%s/.log", dir) >= PATH_MAX)
		return -1;
	for (int again = 0; again < 2; again++) {
		char *nl;
		l->raw = slurp(f, &n);
		if (l->raw && strlen(l->raw) == n && (nl = strchr(l->raw, '\n')) &&
		    sscanf(l->raw, "%16[0-9a-f] %lu", l->id, &l->base) == 2) {
			l->lines = nl + 1;
			l->seq = l->base;
			for (char *s = l->lines; (s = strchr(s, '\n')); s++)
				l->seq++;
			return 0;
		}
		free(l->raw);
		l->raw = NULL;
		/* missing or damaged: a new id makes every client resync fully */
		char id[17];
		random_hex(id, 8);
		if (again || log_create(dir, id, 0, ""))
			break;
	}
	return -1;
}

static int log_add(const char *dir, const char *name)
{
	Path f;
	struct stat st;
	Log l;
	if (snprintf(f, sizeof f, "%s/.log", dir) >= PATH_MAX)
		return -1;
	if (stat(f, &st) || st.st_size < 4 || st.st_size > MAX_LOG) {
		if (log_load(&l, dir))
			return -1;
		int r = 0;
		if (l.seq - l.base > 1) { /* forget the older half */
			unsigned long drop = (l.seq - l.base) / 2;
			char *s = l.lines;
			for (unsigned long i = 0; i < drop; i++)
				s = strchr(s, '\n') + 1;
			r = log_create(dir, l.id, l.base + drop, s);
		}
		free(l.raw);
		if (r)
			return -1;
	}
	int fd = open(f, O_RDWR | O_APPEND | O_CLOEXEC);
	if (fd < 0)
		return -1;
	char line[MAX_NAME + 3], last = '\n';
	off_t end = lseek(fd, 0, SEEK_END);
	if (end > 0 && pread(fd, &last, 1, end - 1) != 1)
		last = '\n';
	/* a torn last line after a power cut gets terminated first */
	int n = snprintf(line, sizeof line, "%s%s\n", last == '\n' ? "" : "\n", name);
	int r = write_all(fd, line, (size_t)n) || fsync(fd);
	return close(fd) || r ? -1 : 0;
}

static int coll_exists(const char *dir)
{
	Path f;
	struct stat st;
	return snprintf(f, sizeof f, "%s/.props", dir) < PATH_MAX && !lstat(f, &st) && S_ISREG(st.st_mode);
}

static int coll_create(const char *user, const char *coll, const Props *p)
{
	Path dir, home;
	if (mkpath(dir, user, coll, NULL) || mkpath(home, user, NULL, NULL))
		return -1;
	if (mkdir(dir, 0700) && errno != EEXIST)
		return -1;
	if (props_save(p, dir)) {
		rmdir(dir);
		return -1;
	}
	sync_dir(home);
	return 0;
}

static int coll_delete(const char *user, const char *coll)
{
	Path dir, f;
	if (mkpath(dir, user, coll, NULL))
		return -1;
	/* .props goes first: from then on the collection does not exist */
	if (snprintf(f, sizeof f, "%s/.props", dir) >= PATH_MAX || unlink(f))
		return -1;
	DIR *d = opendir(dir);
	struct dirent *e;
	while (d && (e = readdir(d)))
		if (strcmp(e->d_name, ".") && strcmp(e->d_name, "..") &&
		    snprintf(f, sizeof f, "%s/%s", dir, e->d_name) < PATH_MAX)
			unlink(f);
	if (d)
		closedir(d);
	rmdir(dir);
	return 0;
}

static void home_init(const char *user)
{
	Path home;
	Props p = {0};
	if (mkpath(home, user, NULL, NULL) || mkdir(home, 0700))
		return;
	sync_dir(g_data);
	props_set(&p, "", "type", "calendar");
	props_set(&p, NS_D, "displayname", "Calendar");
	coll_create(user, "calendar", &p);
	p.n = 0;
	props_set(&p, "", "type", "addressbook");
	props_set(&p, NS_D, "displayname", "Contacts");
	coll_create(user, "contacts", &p);
}

/* Every write makes a new inode, so stat() is enough and no file is read. */
static void etag(char *out, size_t cap, const struct stat *st)
{
	snprintf(out, cap, "\"%llx-%llx-%llx.%lx\"", (unsigned long long)st->st_ino, (unsigned long long)st->st_size,
		 (unsigned long long)st->st_mtim.tv_sec, (unsigned long)st->st_mtim.tv_nsec);
}

/* ------------------------------------------------------------ iCalendar / vCard matching */

/* Reads one unfolded line (without its end) into buf; long ones are cut. */
static int next_line(const char **pp, const char *end, char *buf, size_t cap)
{
	const char *p = *pp;
	size_t n = 0;
	if (p >= end)
		return 0;
	for (; p < end; p++) {
		if (*p == '\n') {
			if (p + 1 < end && (p[1] == ' ' || p[1] == '\t')) {
				p++;
				continue;
			}
			p++;
			break;
		}
		if (*p != '\r' && n + 1 < cap)
			buf[n++] = *p;
	}
	buf[n] = 0;
	*pp = p;
	return 1;
}

/* Splits "group.NAME;PARAMS:value" in place; returns the value. */
static char *split_line(char *line, char **name)
{
	char *s = line, *v = NULL;
	int q = 0;
	for (; *s; s++) {
		if (*s == '"')
			q = !q;
		else if (*s == ':' && !q) {
			v = s + 1;
			*s = 0;
			break;
		}
	}
	line[strcspn(line, ";")] = 0;
	char *dot = strchr(line, '.');
	*name = dot ? dot + 1 : line;
	return v ? v : s;
}

#define LINE 4096
#define DAY 86400LL
#define SLACK (14 * 3600LL) /* largest UTC offset: local times are compared this loosely */

/* YYYYMMDD[THHMMSS[Z]] to seconds. Sets *slack for times without a known zone. */
static int parse_time(const char *s, int64_t *t, int64_t *slack, int *date_only)
{
	int v[6] = {0};
	static const int w[6] = {4, 2, 2, 2, 2, 2};
	const char *p = s;
	int i;
	for (i = 0; i < 6; i++) {
		if (i == 3) {
			if (*p != 'T')
				break;
			p++;
		}
		for (int k = 0; k < w[i]; k++, p++) {
			if (!isdigit((unsigned char)*p))
				return 0;
			v[i] = v[i] * 10 + *p - '0';
		}
	}
	if (v[1] < 1 || v[1] > 12 || v[2] < 1 || v[2] > 31)
		return 0;
	/* days from civil, proleptic Gregorian */
	int64_t y = v[0] - (v[1] <= 2);
	int64_t era = (y >= 0 ? y : y - 399) / 400;
	int64_t yoe = y - era * 400;
	int64_t doy = (153 * (v[1] + (v[1] > 2 ? -3 : 9)) + 2) / 5 + v[2] - 1;
	int64_t days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
	*t = days * DAY + v[3] * 3600 + v[4] * 60 + v[5];
	*date_only = i == 3;
	if (*p != 'Z')
		*slack = SLACK;
	return 1;
}

static int parse_duration(const char *s, int64_t *out)
{
	int64_t total = 0;
	int neg = 0, any = 0;
	if (*s == '+' || *s == '-')
		neg = *s++ == '-';
	if (*s++ != 'P')
		return 0;
	while (*s) {
		if (*s == 'T') {
			s++;
			continue;
		}
		int64_t n = 0;
		int d = 0;
		for (; isdigit((unsigned char)*s) && d < 9; s++, d++)
			n = n * 10 + *s - '0';
		int64_t u = *s == 'W' ? 7 * DAY : *s == 'D' ? DAY : *s == 'H' ? 3600 : *s == 'M' ? 60 : *s == 'S' ? 1 : 0;
		if (!d || !u)
			return 0;
		total += n * u;
		any = 1;
		s++;
	}
	*out = neg ? 0 : total;
	return any;
}

/*
 * Could this component overlap [from, to)? Recurrences are not expanded: a
 * series counts as overlapping unless it starts too late or its UNTIL is too
 * early. So the answer may be a false "yes" but not a false "no".
 */
static int time_match(const Node *tr, const char *s, const char *e, const char *comp)
{
	char line[LINE], *name;
	int64_t from = INT64_MIN / 4, to = INT64_MAX / 4, slack = 0, dummy = 0, t, until = 0, dur = 0;
	int64_t start = 0, stop = 0;
	int have_start = 0, have_stop = 0, have_dur = 0, start_date = 0, stop_date = 0, rrule = 0, have_until = 0;
	int rdate = 0, depth = 0, d;
	const char *a;
	if (strcmp(comp, "VEVENT") && strcmp(comp, "VTODO") && strcmp(comp, "VJOURNAL"))
		return 1;
	if ((a = attr(tr, "start", NULL)))
		parse_time(a, &from, &dummy, &d);
	if ((a = attr(tr, "end", NULL)))
		parse_time(a, &to, &dummy, &d);
	while (next_line(&s, e, line, sizeof line)) {
		char *v = split_line(line, &name);
		if (!strcasecmp(name, "BEGIN"))
			depth++;
		else if (!strcasecmp(name, "END"))
			depth--;
		else if (depth)
			continue;
		else if (!strcasecmp(name, "DTSTART")) {
			if (!parse_time(v, &start, &slack, &start_date))
				return 1;
			have_start = 1;
		} else if (!strcasecmp(name, "DTEND") || !strcasecmp(name, "DUE")) {
			if (!parse_time(v, &stop, &slack, &stop_date))
				return 1;
			have_stop = 1;
		} else if (!strcasecmp(name, "DURATION")) {
			if (!parse_duration(v, &dur))
				return 1;
			have_dur = 1;
		} else if (!strcasecmp(name, "RDATE")) {
			rdate = 1;
		} else if (!strcasecmp(name, "RRULE")) {
			char *u = strcasestr(v, "UNTIL=");
			if (rrule++)
				have_until = 0;
			else if (u && parse_time(u + 6, &t, &slack, &d)) {
				until = d ? t + DAY : t;
				have_until = 1;
			}
		}
	}
	if (!have_start && !have_stop)
		return 1;
	if (!have_start)
		start = stop;
	if (!have_stop)
		stop = have_dur ? start + dur : start_date ? start + DAY : start;
	if (stop < start)
		stop = start;
	if (rdate)
		return 1;
	if (start - slack >= to)
		return 0;
	if (rrule) {
		if (!have_until)
			return 1;
		stop = until + (stop - start);
	}
	/* an instant exactly at the start of the range is inside it */
	return stop + slack > from || (stop == start && start + slack >= from);
}

static int text_match(const Node *tm, const char *val)
{
	const char *type = attr(tm, "match-type", "contains"), *want = tm->text;
	size_t n = tm->tlen, l = strlen(val);
	int octet = !strcmp(attr(tm, "collation", ""), "i;octet"), r;
	int (*cmp)(const char *, const char *, size_t) = octet ? strncmp : strncasecmp;
	if (!strcmp(type, "equals"))
		r = n == l && !cmp(val, want, n);
	else if (!strcmp(type, "starts-with"))
		r = n <= l && !cmp(val, want, n);
	else if (!strcmp(type, "ends-with"))
		r = n <= l && !cmp(val + l - n, want, n);
	else
		r = (octet ? strstr(val, want) : strcasestr(val, want)) != NULL;
	return r != !strcmp(attr(tm, "negate-condition", "no"), "yes");
}

static void unescape(char *v)
{
	char *o = v;
	for (; *v; v++) {
		if (*v == '\\' && v[1]) {
			v++;
			*o++ = *v == 'n' || *v == 'N' ? '\n' : *v;
		} else {
			*o++ = *v;
		}
	}
	*o = 0;
}

static int prop_match(const Node *pf, const char *s, const char *e, const char *ns)
{
	char line[LINE], *name;
	const char *want = attr(pf, "name", "");
	int found = 0, depth = 0, all = !strcmp(attr(pf, "test", "anyof"), "allof");
	while (next_line(&s, e, line, sizeof line)) {
		char *v = split_line(line, &name);
		if (!strcasecmp(name, "BEGIN"))
			depth++;
		else if (!strcasecmp(name, "END"))
			depth--;
		if (depth || strcasecmp(name, want))
			continue;
		found = 1;
		if (kid(pf, ns, "is-not-defined"))
			return 0;
		int tests = 0, hits = 0;
		unescape(v);
		for (Node *k = pf->kid; k; k = k->next)
			if (is(k, ns, "text-match")) {
				tests++;
				hits += text_match(k, v);
			}
		if (!tests || (all ? hits == tests : hits))
			return 1;
	}
	return !found && kid(pf, ns, "is-not-defined") != NULL;
}

/* Does [s, e) directly contain a component that satisfies this comp-filter? */
static int comp_match(const Node *cf, const char *s, const char *e)
{
	char line[LINE], *name;
	const char *want = attr(cf, "name", ""), *at = s, *from = NULL;
	int depth = 0;
	while (s = at, next_line(&at, e, line, sizeof line)) {
		char *v = split_line(line, &name);
		if (!strcasecmp(name, "BEGIN")) {
			if (!depth++ && !strcasecmp(v, want))
				from = at;
		} else if (!strcasecmp(name, "END") && depth && !--depth && from) {
			int ok = 1;
			if (kid(cf, NS_C, "is-not-defined"))
				return 0;
			for (Node *k = cf->kid; k && ok; k = k->next) {
				if (is(k, NS_C, "time-range"))
					ok = time_match(k, from, s, want);
				else if (is(k, NS_C, "prop-filter"))
					ok = prop_match(k, from, s, NS_C);
				else if (is(k, NS_C, "comp-filter"))
					ok = comp_match(k, from, s);
			}
			if (ok)
				return 1;
			from = NULL;
		}
	}
	return kid(cf, NS_C, "is-not-defined") != NULL;
}

static int card_match(const Node *f, const char *s, size_t n)
{
	int all = !strcmp(attr(f, "test", "anyof"), "allof"), tests = 0, hits = 0;
	const char *e = s + n;
	char line[LINE];
	next_line(&s, e, line, sizeof line); /* BEGIN:VCARD */
	for (Node *k = f->kid; k; k = k->next)
		if (is(k, NS_R, "prop-filter")) {
			tests++;
			hits += prop_match(k, s, e, NS_R);
		}
	return !tests || (all ? hits == tests : hits > 0);
}

/* Enough checking to keep garbage out: balanced, one object, right kind. */
static int data_ok(const char *s, size_t n, int card)
{
	char line[LINE], *name;
	const char *e = s + n;
	int depth = 0, comps = 0, tops = 0;
	if (!utf8_ok(s, n))
		return 0;
	while (next_line(&s, e, line, sizeof line)) {
		if (!*line)
			continue;
		char *v = split_line(line, &name);
		if (!strcasecmp(name, "BEGIN")) {
			if (!depth && (tops++ || strcasecmp(v, card ? "VCARD" : "VCALENDAR")))
				return 0;
			if (depth == 1 && strcasecmp(v, "VTIMEZONE"))
				comps++;
			depth++;
		} else if (!depth) {
			return 0;
		} else if (!strcasecmp(name, "END")) {
			depth--;
		}
	}
	return !depth && tops == 1 && (card || comps);
}

/* ------------------------------------------------------------ requests */

typedef struct {
	char *head; /* owns method, target and headers */
	const char *method, *target, *user;
	const char *hn[MAX_HDRS], *hv[MAX_HDRS];
	int nh, http10;
	char userbuf[MAX_NAME + 1];
	const char *body;
	size_t blen;
} Req;

enum { ROOT, HOME, COLL, ITEM };

typedef struct {
	int kind;
	const char *user;
	char coll[MAX_NAME + 1], item[MAX_NAME + 1];
	struct stat st;
	Props props;
} Res;

typedef struct {
	Buf hdr, body;
	int code;
	int close;
} Reply;

static const char *hget(const Req *r, const char *name)
{
	for (int i = 0; i < r->nh; i++)
		if (!strcasecmp(r->hn[i], name))
			return r->hv[i];
	return NULL;
}

static const char *reason(int c)
{
	switch (c) {
	case 200: return "OK";
	case 201: return "Created";
	case 204: return "No Content";
	case 207: return "Multi-Status";
	case 301: return "Moved Permanently";
	case 304: return "Not Modified";
	case 400: return "Bad Request";
	case 401: return "Unauthorized";
	case 403: return "Forbidden";
	case 404: return "Not Found";
	case 405: return "Method Not Allowed";
	case 409: return "Conflict";
	case 412: return "Precondition Failed";
	case 413: return "Content Too Large";
	case 415: return "Unsupported Media Type";
	case 424: return "Failed Dependency";
	case 429: return "Too Many Requests";
	case 431: return "Request Header Fields Too Large";
	case 501: return "Not Implemented";
	case 507: return "Insufficient Storage";
	}
	return "Internal Server Error";
}

/* An RFC 4918 precondition error, e.g. fail(rp, 403, "C:valid-calendar-data") */
static void fail(Reply *rp, int code, const char *cond)
{
	rp->code = code;
	rp->body.n = 0;
	if (cond) {
		puts_(&rp->hdr, "Content-Type: application/xml; charset=utf-8\r\n");
		putf(&rp->body, "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:error" XMLNS "><%s/></D:error>\n", cond);
	}
}

static void put_href(Buf *b, const char *user, const char *coll, const char *item)
{
	puts_(b, "/");
	if (!user)
		return;
	puturl(b, user);
	puts_(b, "/");
	if (!coll || !*coll)
		return;
	puturl(b, coll);
	puts_(b, "/");
	if (item && *item)
		puturl(b, item);
}

static void res_href(Buf *b, const Res *r)
{
	put_href(b, r->kind == ROOT ? NULL : r->user, r->kind >= COLL ? r->coll : NULL, r->kind == ITEM ? r->item : NULL);
}

/*
 * Maps a URL path (or an absolute URL) to a resource of this user.
 * Returns 0, or an HTTP error code. Existence is not checked here.
 */
static int resolve(const char *url, const char *user, Res *r)
{
	char seg[4][MAX_NAME + 1];
	int n = 0;
	memset(r, 0, sizeof *r);
	r->user = user;
	const char *s = strstr(url, "://");
	if (s && s < url + strcspn(url, "/?#")  + 1)
		url = s + 3 + strcspn(s + 3, "/");
	size_t len = strcspn(url, "?#");
	if (len && *url != '/')
		return 400;
	for (const char *p = url, *e = url + len; p < e;) {
		while (p < e && *p == '/')
			p++;
		size_t k = 0;
		while (p + k < e && p[k] != '/')
			k++;
		if (!k)
			break;
		if (n == 3 || urldec(p, k, seg[n], sizeof seg[n]) || !name_ok(seg[n]))
			return 404;
		n++;
		p += k;
	}
	if (n && strcmp(seg[0], user))
		return 403;
	r->kind = n;
	if (n >= COLL)
		strcpy(r->coll, seg[1]);
	if (n == ITEM)
		strcpy(r->item, seg[2]);
	return 0;
}

static int item_stat(Res *r)
{
	Path f;
	return mkpath(f, r->user, r->coll, r->item) || lstat(f, &r->st) || !S_ISREG(r->st.st_mode) ? -1 : 0;
}

/* Fills in props (for a collection and its items) and stat. 0 if it exists. */
static int res_load(Res *r)
{
	Path dir;
	if (r->kind < COLL)
		return 0;
	if (mkpath(dir, r->user, r->coll, NULL) || !coll_exists(dir))
		return -1;
	props_load(&r->props, dir);
	return r->kind == ITEM ? item_stat(r) : 0;
}

/* ------------------------------------------------------------ properties */

static void put_tag(Buf *b, const char *ns, const char *name, int close)
{
	puts_(b, close ? "</" : "<");
	if (!strcmp(ns, NS_D))
		puts_(b, "D:");
	else if (!strcmp(ns, NS_C))
		puts_(b, "C:");
	else if (!strcmp(ns, NS_R))
		puts_(b, "R:");
	else if (!strcmp(ns, NS_S))
		puts_(b, "S:");
	else if (*ns)
		puts_(b, "x:");
	puts_(b, name);
	if (!close && *ns && strcmp(ns, NS_D) && strcmp(ns, NS_C) && strcmp(ns, NS_R) && strcmp(ns, NS_S)) {
		puts_(b, " xmlns:x=\"");
		putx(b, ns, strlen(ns));
		puts_(b, "\"");
	}
	if (!close)
		return;
	puts_(b, ">");
}

static void put_empty(Buf *b, const char *ns, const char *name)
{
	put_tag(b, ns, name, 0);
	puts_(b, "/>");
}

static void put_principal(Buf *b, const char *user)
{
	puts_(b, "<D:href>");
	put_href(b, user, NULL, NULL);
	puts_(b, "</D:href>");
}

static void put_token(Buf *b, const Res *r)
{
	Path dir;
	Log l;
	if (mkpath(dir, r->user, r->coll, NULL) || log_load(&l, dir)) {
		b->bad = 1;
		return;
	}
	putf(b, "data:,%s-%lu", l.id, l.seq);
	free(l.raw);
}

static void put_reports(Buf *b, const Res *r)
{
	static const char *cal[] = {"D:sync-collection", "C:calendar-multiget", "C:calendar-query", NULL};
	static const char *card[] = {"D:sync-collection", "R:addressbook-multiget", "R:addressbook-query", NULL};
	if (r->kind == COLL)
		for (const char **p = is_card(&r->props) ? card : cal; *p; p++)
			putf(b, "<D:supported-report><D:report><%s/></D:report></D:supported-report>", *p);
}

/* Writes the content of a live property. Returns 0 if the resource lacks it. */
static int live_value(Buf *b, Res *r, const char *ns, const char *name)
{
	int coll = r->kind == COLL, item = r->kind == ITEM, card = r->kind >= COLL && is_card(&r->props);
	char t[96];
	if (!strcmp(ns, NS_D)) {
		if (!strcmp(name, "resourcetype")) {
			if (!item)
				puts_(b, "<D:collection/>");
			if (r->kind == HOME)
				puts_(b, "<D:principal/>");
			if (coll)
				puts_(b, card ? "<R:addressbook/>" : "<C:calendar/>");
			return 1;
		}
		if (!strcmp(name, "current-user-principal")) {
			put_principal(b, r->user);
			return 1;
		}
		if (r->kind != ROOT && (!strcmp(name, "owner") || (!strcmp(name, "principal-URL") && r->kind == HOME))) {
			put_principal(b, r->user);
			return 1;
		}
		if (!strcmp(name, "current-user-privilege-set")) {
			static const char *pv[] = {"all", "read", "write", "write-properties", "write-content",
						   "bind", "unbind", "read-current-user-privilege-set", NULL};
			for (const char **p = r->kind == ROOT ? pv + 7 : pv; *p; p++)
				putf(b, "<D:privilege><D:%s/></D:privilege>", *p);
			return 1;
		}
		if (!strcmp(name, "supported-report-set")) {
			put_reports(b, r);
			return 1;
		}
		if (!strcmp(name, "displayname") && r->kind == HOME) {
			putx(b, r->user, strlen(r->user));
			return 1;
		}
		if (!strcmp(name, "sync-token") && coll) {
			put_token(b, r);
			return 1;
		}
		if (!strcmp(name, "getcontenttype") && item) {
			puts_(b, card ? "text/vcard; charset=utf-8" : "text/calendar; charset=utf-8");
			return 1;
		}
		if (!strcmp(name, "getetag") && item) {
			etag(t, sizeof t, &r->st);
			putx(b, t, strlen(t));
			return 1;
		}
		if (!strcmp(name, "getcontentlength") && item) {
			putf(b, "%lld", (long long)r->st.st_size);
			return 1;
		}
		if (!strcmp(name, "getlastmodified") && item) {
			struct tm tm;
			strftime(t, sizeof t, "%a, %d %b %Y %H:%M:%S GMT", gmtime_r(&r->st.st_mtime, &tm));
			puts_(b, t);
			return 1;
		}
		return 0;
	}
	if (!strcmp(ns, NS_S)) {
		if (strcmp(name, "getctag") || !coll)
			return 0;
		put_token(b, r);
		return 1;
	}
	if ((!strcmp(ns, NS_C) && item && !card && !strcmp(name, "calendar-data")) ||
	    (!strcmp(ns, NS_R) && item && card && !strcmp(name, "address-data"))) {
		Path f;
		size_t n;
		char *p = mkpath(f, r->user, r->coll, r->item) ? NULL : slurp(f, &n);
		if (!p)
			return 0;
		putx(b, p, n);
		free(p);
		return 1;
	}
	if (!strcmp(ns, NS_C)) {
		if (r->kind == HOME && (!strcmp(name, "calendar-home-set") || !strcmp(name, "calendar-user-address-set"))) {
			put_principal(b, r->user);
			return 1;
		}
		if (!coll || card)
			return 0;
		if (!strcmp(name, "supported-calendar-component-set")) {
			const char *c = props_get(&r->props, "", "comps");
			if (!c)
				c = "VEVENT,VTODO,VJOURNAL";
			while (*c) {
				size_t k = strcspn(c, ",");
				puts_(b, "<C:comp name=\"");
				putx(b, c, k);
				puts_(b, "\"/>");
				c += k + (c[k] == ',');
			}
			return 1;
		}
		if (!strcmp(name, "supported-calendar-data")) {
			puts_(b, "<C:calendar-data content-type=\"text/calendar\" version=\"2.0\"/>");
			return 1;
		}
	}
	if (!strcmp(ns, NS_R)) {
		if (r->kind == HOME && !strcmp(name, "addressbook-home-set")) {
			put_principal(b, r->user);
			return 1;
		}
		if (coll && card && !strcmp(name, "supported-address-data")) {
			puts_(b, "<R:address-data-type content-type=\"text/vcard\" version=\"3.0\"/>"
				 "<R:address-data-type content-type=\"text/vcard\" version=\"4.0\"/>");
			return 1;
		}
	}
	if (coll && !strcmp(name, "max-resource-size")) {
		putf(b, "%d", MAX_BODY);
		return 1;
	}
	return 0;
}

/* Properties the server computes: clients may not set them. */
static int is_protected(const char *ns, const char *name)
{
	static const char *d[] = {"resourcetype", "current-user-principal", "owner", "principal-URL",
				  "current-user-privilege-set", "supported-report-set", "sync-token", "getcontenttype",
				  "getetag", "getcontentlength", "getlastmodified", "creationdate", "lockdiscovery",
				  "supportedlock", "acl", NULL};
	static const char *c[] = {"calendar-home-set", "calendar-user-address-set", "supported-calendar-component-set",
				  "supported-calendar-data", "max-resource-size", "calendar-data", "addressbook-home-set",
				  "supported-address-data", "address-data", NULL};
	const char **l = !strcmp(ns, NS_D) ? d : !strcmp(ns, NS_C) || !strcmp(ns, NS_R) ? c : NULL;
	if (!*ns || (!strcmp(ns, NS_S) && !strcmp(name, "getctag")))
		return 1;
	for (; l && *l; l++)
		if (!strcmp(*l, name))
			return 1;
	return 0;
}

static void put_prop(Buf *ok, Buf *miss, Res *r, const char *ns, const char *name, int names_only)
{
	size_t mark = ok->n;
	put_tag(ok, ns, name, 0);
	puts_(ok, ">");
	size_t body = ok->n;
	int found = live_value(ok, r, ns, name);
	if (!found && *ns && r->kind == COLL) {
		const char *v = props_get(&r->props, ns, name);
		if (v) {
			putx(ok, v, strlen(v));
			found = 1;
		}
	}
	if (ok->bad)
		return;
	if (found) {
		if (names_only)
			ok->n = body;
		put_tag(ok, ns, name, 1);
	} else {
		ok->n = mark;
		if (miss)
			put_empty(miss, ns, name);
	}
}

/* One <response>. props is the request's <prop>, or NULL for allprop. */
static void put_response(Buf *b, Res *r, const Node *props, int names_only)
{
	static const char *all[] = {"resourcetype", "displayname", "getetag", "getcontenttype", "getcontentlength",
				    "getlastmodified", NULL};
	Buf ok = {0}, miss = {0};
	if (props) {
		for (Node *k = props->kid; k; k = k->next)
			put_prop(&ok, &miss, r, k->ns, k->name, 0);
	} else {
		for (const char **p = all; *p; p++)
			if (r->kind != COLL || strcmp(*p, "displayname"))
				put_prop(&ok, NULL, r, NS_D, *p, names_only);
		for (int i = 0; r->kind == COLL && i < r->props.n; i++)
			if (*r->props.e[i].ns)
				put_prop(&ok, NULL, r, r->props.e[i].ns, r->props.e[i].name, names_only);
	}
	puts_(b, "<D:response><D:href>");
	res_href(b, r);
	puts_(b, "</D:href>");
	if (ok.n || !miss.n) {
		puts_(b, "<D:propstat><D:prop>");
		put(b, ok.p, ok.n);
		puts_(b, "</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>");
	}
	if (miss.n) {
		puts_(b, "<D:propstat><D:prop>");
		put(b, miss.p, miss.n);
		puts_(b, "</D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>");
	}
	puts_(b, "</D:response>\n");
	b->bad |= ok.bad | miss.bad;
	free(ok.p);
	free(miss.p);
}

static void put_gone(Buf *b, const char *href, size_t n)
{
	puts_(b, "<D:response><D:href>");
	putx(b, href, n);
	puts_(b, "</D:href><D:status>HTTP/1.1 404 Not Found</D:status></D:response>\n");
}

static void multistatus(Reply *rp)
{
	rp->code = 207;
	puts_(&rp->hdr, "Content-Type: application/xml; charset=utf-8\r\n");
	puts_(&rp->body, "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus" XMLNS ">\n");
}

static void multistatus_end(Reply *rp) { puts_(&rp->body, "</D:multistatus>\n"); }

/* ------------------------------------------------------------ methods */

static void do_propfind(const Req *q, Res *r, Reply *rp)
{
	Xml x = {0};
	const Node *props = NULL;
	int names = 0;
	if (q->blen) {
		Node *root = xparse(&x, q->body, q->blen);
		if (!root || !is(root, NS_D, "propfind")) {
			xfree(&x);
			fail(rp, 400, NULL);
			return;
		}
		props = kid(root, NS_D, "prop");
		names = kid(root, NS_D, "propname") != NULL;
	}
	const char *depth = hget(q, "Depth");
	Buf *b = &rp->body;
	multistatus(rp);
	put_response(b, r, props, names);
	/* "infinity" is answered like 1 */
	if ((!depth || strcmp(depth, "0")) && r->kind != ITEM) {
		if (r->kind == ROOT) {
			Res h = {.kind = HOME, .user = r->user};
			put_response(b, &h, props, names);
		} else {
			Path dir;
			DIR *d = mkpath(dir, r->user, r->kind == COLL ? r->coll : NULL, NULL) ? NULL : opendir(dir);
			struct dirent *e;
			while (d && !b->bad && (e = readdir(d))) {
				if (!name_ok(e->d_name))
					continue;
				if (r->kind == COLL) {
					strcpy(r->item, e->d_name);
					r->kind = ITEM;
					if (!item_stat(r))
						put_response(b, r, props, names);
					r->kind = COLL;
				} else {
					Res c = {.kind = COLL, .user = r->user};
					strcpy(c.coll, e->d_name);
					if (!res_load(&c))
						put_response(b, &c, props, names);
					props_free(&c.props);
				}
			}
			if (d)
				closedir(d);
		}
	}
	multistatus_end(rp);
	xfree(&x);
}

/* Walks the <set>/<remove> blocks of PROPPATCH, MKCALENDAR and MKCOL.
 * Returns the first property that is not allowed, or NULL. */
static const Node *apply_props(const Node *root, Props *p, int creating)
{
	for (Node *s = root->kid; s; s = s->next) {
		int set = is(s, NS_D, "set");
		Node *pr = kid(s, NS_D, "prop");
		if ((!set && !is(s, NS_D, "remove")) || !pr)
			continue;
		for (Node *k = pr->kid; k; k = k->next) {
			if (creating && is(k, NS_D, "resourcetype")) {
				props_set(p, "", "type",
					  kid(k, NS_C, "calendar") ? "calendar"
					  : kid(k, NS_R, "addressbook") ? "addressbook" : NULL);
				continue;
			}
			if (creating && is(k, NS_C, "supported-calendar-component-set")) {
				static char comps[64];
				*comps = 0;
				for (Node *c = k->kid; c; c = c->next) {
					const char *n = attr(c, "name", "");
					if (strcmp(n, "VEVENT") && strcmp(n, "VTODO") && strcmp(n, "VJOURNAL"))
						continue;
					if (!strstr(comps, n))
						sprintf(comps + strlen(comps), "%s%s", *comps ? "," : "", n);
				}
				if (*comps)
					props_set(p, "", "comps", comps);
				continue;
			}
			/* only plain text values are kept */
			if (is_protected(k->ns, k->name) || (set && (k->kid || k->tlen > 32768)) ||
			    strpbrk(k->ns, "\t\r\n") ||
			    props_set(p, k->ns, k->name, set ? k->text : NULL)) {
				if (!creating)
					return k;
			}
		}
	}
	return NULL;
}

static void do_proppatch(const Req *q, Res *r, Reply *rp)
{
	Xml x;
	Node *root = xparse(&x, q->body, q->blen);
	if (!root || !is(root, NS_D, "propertyupdate")) {
		xfree(&x);
		fail(rp, 400, NULL);
		return;
	}
	const Node *bad = NULL;
	if (r->kind == COLL) {
		Path dir;
		bad = apply_props(root, &r->props, 0);
		if (!bad && (mkpath(dir, r->user, r->coll, NULL) || props_save(&r->props, dir))) {
			xfree(&x);
			fail(rp, 507, NULL);
			return;
		}
	}
	multistatus(rp);
	Buf *b = &rp->body;
	puts_(b, "<D:response><D:href>");
	res_href(b, r);
	puts_(b, "</D:href>");
	for (Node *s = root->kid; s; s = s->next) {
		Node *pr = kid(s, NS_D, "prop");
		for (Node *k = pr ? pr->kid : NULL; k; k = k->next) {
			int code = r->kind != COLL || k == bad ? 403 : bad ? 424 : 200;
			puts_(b, "<D:propstat><D:prop>");
			put_empty(b, k->ns, k->name);
			putf(b, "</D:prop><D:status>HTTP/1.1 %d %s</D:status></D:propstat>", code, reason(code));
		}
	}
	puts_(b, "</D:response>\n");
	multistatus_end(rp);
	xfree(&x);
}

static void do_mkcol(const Req *q, Res *r, Reply *rp, int calendar)
{
	Xml x = {0};
	Props p = {0};
	Path dir;
	if (r->kind != COLL) {
		fail(rp, r->kind == ITEM ? 403 : 405, NULL);
		return;
	}
	if (mkpath(dir, r->user, r->coll, NULL) || coll_exists(dir)) {
		fail(rp, 405, "D:resource-must-be-null");
		return;
	}
	if (calendar)
		props_set(&p, "", "type", "calendar");
	if (q->blen) {
		Node *root = xparse(&x, q->body, q->blen);
		if (!root || !(is(root, NS_C, "mkcalendar") || is(root, NS_D, "mkcol"))) {
			xfree(&x);
			fail(rp, 400, NULL);
			return;
		}
		apply_props(root, &p, 1);
	}
	if (!props_get(&p, "", "type"))
		fail(rp, 403, "D:valid-resourcetype");
	else if (coll_create(r->user, r->coll, &p))
		fail(rp, 507, NULL);
	else
		rp->code = 201;
	xfree(&x);
}

/* 1 if the If-Match / If-None-Match headers allow a write */
static int may_write(const Req *q, int exists, const struct stat *st)
{
	char t[96];
	const char *m = hget(q, "If-Match"), *n = hget(q, "If-None-Match");
	if (exists)
		etag(t, sizeof t, st);
	if (m && (!exists || (strcmp(m, "*") && !strstr(m, t))))
		return 0;
	if (n && exists && (!strcmp(n, "*") || strstr(n, t)))
		return 0;
	return 1;
}

static void do_put(const Req *q, Res *r, int exists, Reply *rp)
{
	Path dir;
	char t[96];
	int card = is_card(&r->props);
	if (!may_write(q, exists, &r->st)) {
		fail(rp, 412, NULL);
		return;
	}
	if (!data_ok(q->body, q->blen, card)) {
		fail(rp, 403, card ? "R:valid-address-data" : "C:valid-calendar-data");
		return;
	}
	if (mkpath(dir, r->user, r->coll, NULL) || log_add(dir, r->item) || store(dir, r->item, q->body, q->blen) ||
	    item_stat(r)) {
		fail(rp, 507, NULL);
		return;
	}
	etag(t, sizeof t, &r->st);
	putf(&rp->hdr, "ETag: %s\r\n", t);
	rp->code = exists ? 204 : 201;
}

static void do_delete(const Req *q, Res *r, Reply *rp)
{
	Path dir, f;
	if (r->kind < COLL) {
		fail(rp, 403, NULL);
	} else if (r->kind == COLL) {
		rp->code = coll_delete(r->user, r->coll) ? 500 : 204;
	} else if (!may_write(q, 1, &r->st)) {
		fail(rp, 412, NULL);
	} else if (mkpath(dir, r->user, r->coll, NULL) || mkpath(f, r->user, r->coll, r->item) ||
		   log_add(dir, r->item) || unlink(f)) {
		fail(rp, 507, NULL);
	} else {
		sync_dir(dir);
		rp->code = 204;
	}
}

static void do_get(const Req *q, Res *r, Reply *rp)
{
	char t[96];
	const char *inm = hget(q, "If-None-Match");
	if (r->kind != ITEM) {
		puts_(&rp->hdr, "Content-Type: text/plain; charset=utf-8\r\n");
		putf(&rp->body, "minidav %s is running. Use this address in a CalDAV/CardDAV app.\n", VERSION);
		rp->code = 200;
		return;
	}
	etag(t, sizeof t, &r->st);
	putf(&rp->hdr, "ETag: %s\r\n", t);
	if (inm && (!strcmp(inm, "*") || strstr(inm, t))) {
		rp->code = 304;
		return;
	}
	Path f;
	size_t n;
	char *p = mkpath(f, r->user, r->coll, r->item) ? NULL : slurp(f, &n);
	if (!p) {
		fail(rp, 500, NULL);
		return;
	}
	putf(&rp->hdr, "Content-Type: %s; charset=utf-8\r\n", is_card(&r->props) ? "text/vcard" : "text/calendar");
	put(&rp->body, p, n);
	free(p);
	rp->code = 200;
}

static void report_multiget(const Node *root, Res *r, const Node *props, Reply *rp)
{
	for (Node *k = root->kid; k && !rp->body.bad; k = k->next) {
		if (!is(k, NS_D, "href"))
			continue;
		char *s = k->text;
		size_t n = k->tlen;
		while (n && xsp(*s))
			s++, n--;
		while (n && xsp(s[n - 1]))
			s[--n] = 0;
		Res t;
		if (!resolve(s, r->user, &t) && t.kind == ITEM && !strcmp(t.coll, r->coll)) {
			strcpy(r->item, t.item);
			if (!item_stat(r)) {
				r->kind = ITEM;
				put_response(&rp->body, r, props, 0);
				r->kind = COLL;
				continue;
			}
		}
		put_gone(&rp->body, s, n);
	}
}

static void report_query(const Node *root, Res *r, const Node *props, Reply *rp)
{
	int card = is_card(&r->props);
	const Node *f = kid(root, card ? NS_R : NS_C, "filter"), *cf = f && !card ? kid(f, NS_C, "comp-filter") : NULL;
	const Node *lim = kid(root, NS_R, "limit"), *nr = lim ? kid(lim, NS_R, "nresults") : NULL;
	long left = nr ? strtol(nr->text, NULL, 10) : LONG_MAX;
	Path dir, p;
	struct dirent *e;
	DIR *d = mkpath(dir, r->user, r->coll, NULL) ? NULL : opendir(dir);
	while (d && !rp->body.bad && (e = readdir(d))) {
		size_t n;
		if (!name_ok(e->d_name) || mkpath(p, r->user, r->coll, e->d_name))
			continue;
		strcpy(r->item, e->d_name);
		if (item_stat(r))
			continue;
		if (cf || (card && f)) {
			char *s = slurp(p, &n);
			int hit = s && (card ? card_match(f, s, n) : comp_match(cf, s, s + n));
			free(s);
			if (!hit)
				continue;
		}
		if (left-- <= 0) {
			puts_(&rp->body, "<D:response><D:href>");
			put_href(&rp->body, r->user, r->coll, NULL);
			puts_(&rp->body, "</D:href><D:status>HTTP/1.1 507 Insufficient Storage</D:status></D:response>\n");
			break;
		}
		r->kind = ITEM;
		put_response(&rp->body, r, props, 0);
		r->kind = COLL;
	}
	if (d)
		closedir(d);
}

static int cmp_str(const void *a, const void *b) { return strcmp(*(char *const *)a, *(char *const *)b); }

static void report_sync(const Node *root, Res *r, const Node *props, Reply *rp)
{
	const Node *tk = kid(root, NS_D, "sync-token");
	Path dir;
	Log l;
	char id[17] = "", *s;
	unsigned long since = 0;
	if (mkpath(dir, r->user, r->coll, NULL) || log_load(&l, dir)) {
		fail(rp, 500, NULL);
		return;
	}
	int initial = !tk || !tk->text[strspn(tk->text, " \t\r\n")];
	if (!initial && (sscanf(tk->text, " data:,%16[0-9a-f]-%lu", id, &since) != 2 || strcmp(id, l.id) ||
			 since < l.base || since > l.seq)) {
		free(l.raw);
		fail(rp, 403, "D:valid-sync-token");
		return;
	}
	multistatus(rp);
	if (initial) {
		report_query(root, r, props, rp);
	} else if (l.seq > since) {
		size_t n = 0, max = l.seq - since;
		char **v = calloc(max, sizeof *v);
		s = l.lines;
		for (unsigned long i = l.base; i < since; i++)
			s = strchr(s, '\n') + 1;
		for (char *nl; v && n < max && (nl = strchr(s, '\n')); s = nl + 1) {
			*nl = 0;
			v[n++] = s;
		}
		if (!v)
			rp->body.bad = 1;
		else
			qsort(v, n, sizeof *v, cmp_str);
		for (size_t i = 0; i < n; i++) {
			if (!name_ok(v[i]) || (i && !strcmp(v[i], v[i - 1])))
				continue;
			strcpy(r->item, v[i]);
			if (!item_stat(r)) {
				r->kind = ITEM;
				put_response(&rp->body, r, props, 0);
				r->kind = COLL;
			} else {
				Buf h = {0};
				put_href(&h, r->user, r->coll, r->item);
				put_gone(&rp->body, h.p, h.n);
				free(h.p);
			}
		}
		free(v);
	}
	putf(&rp->body, "<D:sync-token>data:,%s-%lu</D:sync-token>\n", l.id, l.seq);
	free(l.raw);
	multistatus_end(rp);
}

static void do_report(const Req *q, Res *r, Reply *rp)
{
	Xml x;
	Node *root = xparse(&x, q->body, q->blen);
	static Node none = {.text = (char *)""};
	const Node *props = root ? kid(root, NS_D, "prop") : NULL;
	int card = r->kind == COLL && is_card(&r->props);
	const char *ns = card ? NS_R : NS_C;
	if (!props)
		props = &none;
	if (!root) {
		fail(rp, 400, NULL);
	} else if (r->kind == COLL && is(root, NS_D, "sync-collection")) {
		report_sync(root, r, props, rp);
	} else if (r->kind == COLL && is(root, ns, card ? "addressbook-multiget" : "calendar-multiget")) {
		multistatus(rp);
		report_multiget(root, r, props, rp);
		multistatus_end(rp);
	} else if (r->kind == COLL && is(root, ns, card ? "addressbook-query" : "calendar-query")) {
		multistatus(rp);
		report_query(root, r, props, rp);
		multistatus_end(rp);
	} else {
		fail(rp, 403, "D:supported-report");
	}
	xfree(&x);
}

static void dispatch(const Req *q, Reply *rp)
{
	const char *m = q->method;
	Res r;
	int e = resolve(q->target, q->user, &r);
	puts_(&rp->hdr, "DAV: 1, 3, calendar-access, addressbook, extended-mkcol\r\n");
	if (e) {
		fail(rp, e, NULL);
		return;
	}
	home_init(q->user);
	int exists = !res_load(&r);
	if (!strcmp(m, "OPTIONS")) {
		puts_(&rp->hdr, "Allow: OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, REPORT, MKCOL, MKCALENDAR\r\n");
		rp->code = 200;
	} else if (!strcmp(m, "MKCALENDAR") || !strcmp(m, "MKCOL")) {
		do_mkcol(q, &r, rp, m[2] == 'C' && m[3] == 'A');
	} else if (!strcmp(m, "PUT")) {
		if (r.kind != ITEM)
			fail(rp, 405, NULL);
		else if (!r.props.raw) /* no such collection */
			fail(rp, 409, NULL);
		else
			do_put(q, &r, exists, rp);
	} else if (strcmp(m, "GET") && strcmp(m, "HEAD") && strcmp(m, "DELETE") && strcmp(m, "PROPFIND") &&
		   strcmp(m, "PROPPATCH") && strcmp(m, "REPORT")) {
		fail(rp, 501, NULL);
	} else if (!exists) {
		fail(rp, 404, NULL);
	} else if (!strcmp(m, "PROPFIND")) {
		do_propfind(q, &r, rp);
	} else if (!strcmp(m, "PROPPATCH")) {
		do_proppatch(q, &r, rp);
	} else if (!strcmp(m, "REPORT")) {
		do_report(q, &r, rp);
	} else if (!strcmp(m, "DELETE")) {
		do_delete(q, &r, rp);
	} else {
		do_get(q, &r, rp);
	}
	props_free(&r.props);
}

/* ------------------------------------------------------------ login */

static int same(const char *a, const char *b)
{
	size_t n = strlen(a);
	unsigned char d = 0;
	if (n != strlen(b))
		return 0;
	while (n--)
		d |= (unsigned char)(a[n] ^ b[n]);
	return !d;
}

static int user_ok(const char *u)
{
	if (!name_ok(u))
		return 0;
	for (; *u; u++)
		if (!isalnum((unsigned char)*u) && !strchr("._@+-", *u))
			return 0;
	return 1;
}

static int check_password(const char *user, const char *pass)
{
	/* unknown users cost the same time as known ones */
	char hash[256] = "$6$0123456789abcdef$";
	char line[512];
	int known = 0;
	FILE *f = fopen(g_users, "re");
	if (!f)
		fprintf(stderr, "minidav: cannot read %s: %s\n", g_users, strerror(errno));
	while (f && fgets(line, sizeof line, f)) {
		line[strcspn(line, "\r\n")] = 0;
		char *c = strchr(line, ':');
		if (!c)
			continue;
		*c = 0;
		if (!strcmp(line, user) && c[1] == '$' && strlen(c + 1) < sizeof hash) {
			strcpy(hash, c + 1);
			known = 1;
		}
	}
	if (f)
		fclose(f);
	char *r = crypt(pass, hash);
	return r && known && same(r, hash);
}

static int b64dec(const char *s, char *out, size_t cap)
{
	static const char abc[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
	uint32_t v = 0;
	int bits = 0;
	size_t o = 0;
	for (; *s && *s != '='; s++) {
		const char *p = strchr(abc, *s);
		if (!p)
			return -1;
		v = v << 6 | (uint32_t)(p - abc);
		if ((bits += 6) >= 8) {
			bits -= 8;
			int c = v >> bits & 255;
			if (!c || o + 1 >= cap)
				return -1;
			out[o++] = (char)c;
		}
	}
	out[o] = 0;
	return 0;
}

/*
 * Returns 0 and sets q->user, or 401/429. The slow hash runs once per login:
 * accepted credentials are remembered until the users file changes.
 */
static int login(Req *q, const char *peer)
{
	static char seen[8][512];
	static int next;
	static struct stat was;
	static struct {
		char peer[INET6_ADDRSTRLEN];
		int n;
		time_t t;
	} bad[32];
	char cred[512];
	struct stat st = {0};
	const char *a = hget(q, "Authorization");
	if (!a || strncasecmp(a, "Basic ", 6) || b64dec(a + 6 + strspn(a + 6, " "), cred, sizeof cred))
		return 401;
	char *pass = strchr(cred, ':');
	if (!pass)
		return 401;
	if (stat(g_users, &st) || st.st_mtim.tv_sec != was.st_mtim.tv_sec || st.st_mtim.tv_nsec != was.st_mtim.tv_nsec ||
	    st.st_ino != was.st_ino || st.st_size != was.st_size)
		memset(seen, 0, sizeof seen);
	was = st;
	int ok = 0;
	for (int i = 0; i < 8; i++)
		ok |= *seen[i] && same(seen[i], cred);
	if (!ok) {
		struct timespec now;
		int slot = 0;
		clock_gettime(CLOCK_MONOTONIC, &now);
		for (int i = 0; i < 32; i++) {
			if (!strcmp(bad[i].peer, peer)) {
				slot = i;
				break;
			}
			if (bad[i].t < bad[slot].t)
				slot = i;
		}
		if (strcmp(bad[slot].peer, peer) || now.tv_sec - bad[slot].t > FAIL_SECS) {
			snprintf(bad[slot].peer, sizeof bad[slot].peer, "%s", peer);
			bad[slot].n = 0;
		}
		if (bad[slot].n >= FAIL_MAX)
			return 429;
		*pass = 0;
		ok = user_ok(cred) && check_password(cred, pass + 1);
		if (!ok) {
			bad[slot].n++;
			bad[slot].t = now.tv_sec;
			fprintf(stderr, "minidav: failed login from %s\n", peer);
			return 401;
		}
		bad[slot].n = 0;
		*pass = ':';
		strcpy(seen[next++ % 8], cred);
	}
	*pass = 0;
	strcpy(q->userbuf, cred);
	q->user = q->userbuf;
	return 0;
}

/* ------------------------------------------------------------ HTTP */

typedef struct {
	int fd;
	char peer[INET6_ADDRSTRLEN];
	Buf in;
	char *out;
	size_t outn, outoff;
	Req q;
	int have_head, chunked, early; /* early: answer with this code */
	size_t need;		       /* Content-Length */
	int closing;		       /* 1: close after writing, 2: lingering */
	time_t last;
} Conn;

static time_t mono(void)
{
	struct timespec t;
	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec;
}

static void conn_free(Conn *c)
{
	close(c->fd);
	free(c->in.p);
	free(c->out);
	free(c->q.head);
	memset(c, 0, sizeof *c);
	c->fd = -1;
}

/* Splits the head into method, target and headers. 0 or an error code. */
static int parse_head(Conn *c, size_t n)
{
	Req *q = &c->q;
	char *s = malloc(n + 1);
	if (!s)
		return 500;
	memcpy(s, c->in.p, n);
	s[n] = 0;
	free(q->head);
	memset(q, 0, sizeof *q);
	q->head = s;
	q->method = q->target = "";
	if (strlen(s) != n)
		return 400;
	char *eol = strstr(s, "\r\n");
	*eol = 0;
	char *a = strchr(s, ' '), *b = a ? strchr(a + 1, ' ') : NULL;
	if (!b)
		return 400;
	*a = *b = 0;
	q->method = s;
	q->target = a + 1;
	if (strncmp(b + 1, "HTTP/1.", 7))
		return 400;
	q->http10 = b[8] == '0';
	for (s = eol + 2; *s && strncmp(s, "\r\n", 2); s = eol + 2) {
		eol = strstr(s, "\r\n");
		if (!eol || q->nh == MAX_HDRS)
			return 431;
		*eol = 0;
		char *v = strchr(s, ':');
		if (!v || v == s || s + strcspn(s, " \t") < v) /* no blanks before the colon */
			return 400;
		*v++ = 0;
		v += strspn(v, " \t");
		for (char *t = eol; t > v && (t[-1] == ' ' || t[-1] == '\t');)
			*--t = 0;
		if (hget(q, s) && (!strcasecmp(s, "Content-Length") || !strcasecmp(s, "Transfer-Encoding") ||
				   !strcasecmp(s, "Authorization")))
			return 400;
		q->hn[q->nh] = s;
		q->hv[q->nh++] = v;
	}
	const char *cl = hget(q, "Content-Length"), *te = hget(q, "Transfer-Encoding");
	c->chunked = te != NULL;
	c->need = 0;
	if (te && (cl || strcasecmp(te, "chunked")))
		return 400;
	if (cl) {
		if (!*cl || cl[strspn(cl, "0123456789")] || strlen(cl) > 18)
			return 400;
		unsigned long long v = strtoull(cl, NULL, 10);
		if (v > MAX_BODY)
			return 413;
		c->need = (size_t)v;
	}
	return 0;
}

/* Decodes a complete chunked body in place.
 * Returns bytes consumed, 0 if more data is needed, -1 on error. */
static ssize_t unchunk(char *p, size_t n, size_t *out)
{
	size_t i = 0, o = 0;
	for (int pass = 0; pass < 2; pass++) { /* first pass only checks */
		i = o = 0;
		for (;;) {
			char *nl = memchr(p + i, '\n', n - i);
			if (!nl)
				return n - i > 256 ? -1 : 0;
			size_t len = 0, k = i;
			for (; isxdigit((unsigned char)p[k]); k++) {
				int ch = p[k];
				len = len * 16 + (size_t)(isdigit(ch) ? ch - '0' : (ch | 32) - 'a' + 10);
				if (len > MAX_BODY)
					return -2;
			}
			if (k == i)
				return -1;
			i = (size_t)(nl - p) + 1;
			if (!len)
				break;
			if (o + len > MAX_BODY)
				return -2;
			if (n - i < len + 2)
				return 0;
			if (p[i + len] != '\r' || p[i + len + 1] != '\n')
				return -1;
			if (pass)
				memmove(p + o, p + i, len);
			o += len;
			i += len + 2;
		}
		/* trailers, up to an empty line */
		for (;;) {
			char *nl = memchr(p + i, '\n', n - i);
			if (!nl)
				return n - i > 4096 ? -1 : 0;
			size_t l = (size_t)(nl - (p + i));
			i += l + 1;
			if (!l || (l == 1 && nl[-1] == '\r'))
				break;
		}
	}
	*out = o;
	return (ssize_t)i;
}

static void answer(Conn *c, int code)
{
	Reply rp = {0};
	Req *q = &c->q;
	const char *cn = hget(q, "Connection");
	int head = !strcmp(q->method, "HEAD");
	if (code) {
		fail(&rp, code, NULL);
		if (code == 401)
			puts_(&rp.hdr, "WWW-Authenticate: Basic realm=\"minidav\", charset=\"UTF-8\"\r\n");
		if (code == 429)
			putf(&rp.hdr, "Retry-After: %d\r\n", FAIL_SECS);
		if (code == 301)
			puts_(&rp.hdr, "Location: /\r\n");
	} else {
		dispatch(q, &rp);
	}
	if (rp.body.bad || rp.hdr.bad) {
		free(rp.body.p);
		free(rp.hdr.p);
		memset(&rp, 0, sizeof rp);
		rp.code = 507;
	}
	if (q->http10 || (cn && !strcasecmp(cn, "close")))
		c->closing = 1;
	Buf o = {0};
	putf(&o, "HTTP/1.1 %d %s\r\n", rp.code, reason(rp.code));
	put(&o, rp.hdr.p, rp.hdr.n);
	if (rp.code != 204 && rp.code != 304)
		putf(&o, "Content-Length: %zu\r\n", rp.body.n);
	puts_(&o, c->closing ? "Connection: close\r\n\r\n" : "\r\n");
	if (!head && rp.code != 304)
		put(&o, rp.body.p, rp.body.n);
	if (g_verbose)
		fprintf(stderr, "minidav: %s %s %s %d %zu\n", c->peer, q->method, q->target, rp.code, rp.body.n);
	free(rp.body.p);
	free(rp.hdr.p);
	if (o.bad) {
		free(o.p);
		o = (Buf){0};
		c->closing = 1;
	}
	c->out = o.p;
	c->outn = o.n;
	c->outoff = 0;
}

static void consume(Conn *c, size_t n)
{
	memmove(c->in.p, c->in.p + n, c->in.n - n);
	c->in.n -= n;
	c->in.p[c->in.n] = 0;
	if (!c->in.n) { /* give a large request's memory back */
		free(c->in.p);
		memset(&c->in, 0, sizeof c->in);
	}
	c->have_head = 0;
	c->early = 0;
}

/* Handles what has arrived so far. Produces at most one reply. */
static void progress(Conn *c)
{
	Buf *in = &c->in;
	if (c->out || c->closing || !in->n)
		return;
	if (!c->have_head) {
		size_t skip = 0;
		while (skip < in->n && (in->p[skip] == '\r' || in->p[skip] == '\n'))
			skip++;
		if (skip) {
			consume(c, skip);
			if (!in->n)
				return;
		}
		char *e = memmem(in->p, in->n, "\r\n\r\n", 4);
		if (!e || (size_t)(e - in->p) > MAX_HEAD) {
			if (in->n > MAX_HEAD) {
				free(c->q.head);
				memset(&c->q, 0, sizeof c->q);
				c->q.method = c->q.target = "";
				c->closing = 1;
				answer(c, 431);
			}
			return;
		}
		size_t n = (size_t)(e - in->p) + 4;
		int err = parse_head(c, n);
		if (err) {
			c->closing = 1;
			answer(c, err);
			return;
		}
		if (!strncmp(c->q.target, "/.well-known/ca", 15))
			c->early = 301;
		else
			c->early = login(&c->q, c->peer);
		c->have_head = 1;
		memmove(in->p, in->p + n, in->n - n);
		in->n -= n;
		in->p[in->n] = 0;
		int expect = hget(&c->q, "Expect") != NULL;
		/* Without a login only a small body is worth reading. */
		if (c->early && (c->chunked || c->need > DRAIN_MAX || (expect && c->need))) {
			c->closing = 1;
			answer(c, c->early);
			return;
		}
		if (expect && in->n < c->need + (size_t)c->chunked) {
			static const char go[] = "HTTP/1.1 100 Continue\r\n\r\n";
			if (send(c->fd, go, sizeof go - 1, MSG_NOSIGNAL) != sizeof go - 1)
				c->closing = 2;
		}
	}
	size_t used = c->need, len = c->need;
	if (c->chunked) {
		ssize_t k = in->n ? unchunk(in->p, in->n, &len) : 0;
		if (!k)
			return;
		if (k < 0) {
			c->closing = 1;
			answer(c, k == -2 ? 413 : 400);
			return;
		}
		used = (size_t)k;
	} else if (in->n < c->need) {
		return;
	}
	c->q.body = in->p ? in->p : "";
	c->q.blen = len;
	answer(c, c->early);
	consume(c, used);
}

static void on_readable(Conn *c)
{
	char tmp[16384];
	ssize_t n = recv(c->fd, tmp, sizeof tmp, 0);
	if (n < 0 && (errno == EAGAIN || errno == EINTR))
		return;
	if (n <= 0) {
		conn_free(c);
		return;
	}
	if (c->closing == 2) /* discard, so that the client can read our reply */
		return;
	c->last = mono();
	put(&c->in, tmp, (size_t)n);
	if (c->in.bad || c->in.n > 2 * MAX_BODY + MAX_HEAD) {
		conn_free(c);
		return;
	}
	progress(c);
}

static void on_writable(Conn *c)
{
	ssize_t n = send(c->fd, c->out + c->outoff, c->outn - c->outoff, MSG_NOSIGNAL);
	if (n < 0 && (errno == EAGAIN || errno == EINTR))
		return;
	if (n < 0) {
		conn_free(c);
		return;
	}
	c->last = mono();
	c->outoff += (size_t)n;
	if (c->outoff < c->outn)
		return;
	free(c->out);
	c->out = NULL;
	if (c->closing) {
		shutdown(c->fd, SHUT_WR);
		c->closing = 2;
		return;
	}
	progress(c); /* a pipelined request may be waiting */
}

static int listen_on(const char *spec)
{
	char host[INET6_ADDRSTRLEN];
	struct sockaddr_storage ss = {0};
	socklen_t sl;
	int one = 1;
	const char *colon = strrchr(spec, ':');
	long port = colon ? strtol(colon + 1, NULL, 10) : 0;
	if (port < 1 || port > 65535)
		goto bad;
	size_t n = (size_t)(colon - spec);
	if (n > 2 && *spec == '[' && spec[n - 1] == ']')
		spec++, n -= 2;
	if (n >= sizeof host)
		goto bad;
	memcpy(host, spec, n);
	host[n] = 0;
	struct sockaddr_in *v4 = (void *)&ss;
	struct sockaddr_in6 *v6 = (void *)&ss;
	if (inet_pton(AF_INET, host, &v4->sin_addr) == 1) {
		v4->sin_family = AF_INET;
		v4->sin_port = htons((uint16_t)port);
		sl = sizeof *v4;
	} else if (inet_pton(AF_INET6, host, &v6->sin6_addr) == 1) {
		v6->sin6_family = AF_INET6;
		v6->sin6_port = htons((uint16_t)port);
		sl = sizeof *v6;
	} else {
		goto bad;
	}
	int fd = socket(ss.ss_family, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
	if (fd >= 0) {
		setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
		if (ss.ss_family == AF_INET6)
			setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &one, sizeof one);
		if (!bind(fd, (void *)&ss, sl) && !listen(fd, 16))
			return fd;
	}
	fprintf(stderr, "minidav: cannot listen on %s port %ld: %s\n", host, port, strerror(errno));
	return -1;
bad:
	fprintf(stderr, "minidav: bad address '%s', expected ADDRESS:PORT\n", spec);
	return -1;
}

static void accept_one(int lfd, Conn *cs)
{
	struct sockaddr_storage ss;
	socklen_t sl = sizeof ss;
	int fd = accept4(lfd, (void *)&ss, &sl, SOCK_NONBLOCK | SOCK_CLOEXEC);
	if (fd < 0)
		return;
	Conn *c = NULL;
	for (int i = 0; i < MAX_CONN && !c; i++)
		if (cs[i].fd < 0)
			c = &cs[i];
	if (!c) { /* full: the one that has been quiet the longest goes */
		c = &cs[0];
		for (int i = 1; i < MAX_CONN; i++)
			if (cs[i].last < c->last)
				c = &cs[i];
		conn_free(c);
	}
	c->fd = fd;
	c->last = mono();
	if (ss.ss_family == AF_INET)
		inet_ntop(AF_INET, &((struct sockaddr_in *)&ss)->sin_addr, c->peer, sizeof c->peer);
	else
		inet_ntop(AF_INET6, &((struct sockaddr_in6 *)&ss)->sin6_addr, c->peer, sizeof c->peer);
}

static volatile sig_atomic_t g_stop;

static void on_signal(int s)
{
	(void)s;
	g_stop = 1;
}

static int serve(int *lfd, int nl)
{
	static Conn cs[MAX_CONN];
	struct pollfd pf[MAX_LISTEN + MAX_CONN];
	for (int i = 0; i < MAX_CONN; i++)
		cs[i].fd = -1;
	while (!g_stop) {
		for (int i = 0; i < nl; i++)
			pf[i] = (struct pollfd){.fd = lfd[i], .events = POLLIN};
		for (int i = 0; i < MAX_CONN; i++)
			pf[nl + i] = (struct pollfd){.fd = cs[i].fd, .events = cs[i].out ? POLLOUT : POLLIN};
		int any = 0;
		for (int i = 0; i < MAX_CONN; i++)
			any |= cs[i].fd >= 0;
		if (poll(pf, (nfds_t)(nl + MAX_CONN), any ? 1000 : -1) < 0 && errno != EINTR)
			return 1;
		time_t now = mono();
		for (int i = 0; i < MAX_CONN && !g_stop; i++) {
			Conn *c = &cs[i];
			if (c->fd < 0)
				continue;
			if (pf[nl + i].revents) {
				if (c->out)
					on_writable(c);
				else
					on_readable(c);
			}
			if (c->fd >= 0 && now - c->last > (c->closing == 2 ? LINGER_SECS : IDLE_SECS))
				conn_free(c);
		}
		for (int i = 0; i < nl; i++)
			if (pf[i].revents)
				accept_one(lfd[i], cs);
	}
	return 0;
}

/* ------------------------------------------------------------ command line */

static int cmd_passwd(const char *file, const char *user)
{
	char pw[256], salt[40] = "$6$", *nl;
	struct termios was, now;
	int tty = !tcgetattr(0, &was);
	if (!user_ok(user)) {
		fprintf(stderr, "minidav: a user name may contain letters, digits and . _ @ + -\n");
		return 1;
	}
	if (tty) {
		fprintf(stderr, "Password for %s: ", user);
		now = was;
		now.c_lflag &= ~(tcflag_t)ECHO;
		tcsetattr(0, TCSAFLUSH, &now);
	}
	char *got = fgets(pw, sizeof pw, stdin);
	if (tty) {
		tcsetattr(0, TCSAFLUSH, &was);
		fputc('\n', stderr);
	}
	if (!got || !(nl = strchr(pw, '\n')) || nl == pw) {
		fprintf(stderr, "minidav: no password, or one that is too long\n");
		return 1;
	}
	*nl = 0;
	random_hex(salt + 3, 8);
	strcat(salt, "$");
	const char *h = crypt(pw, salt);
	if (!h || strncmp(h, "$6$", 3)) {
		fprintf(stderr, "minidav: this libc has no SHA-512 crypt\n");
		return 1;
	}
	Buf b = {0};
	size_t n = 0, ul = strlen(user);
	char *old = slurp(file, &n);
	for (char *s = old, *e; s && *s; s = e) {
		e = s + strcspn(s, "\n");
		if (*e)
			e++;
		if (strncmp(s, user, ul) || s[ul] != ':') {
			put(&b, s, (size_t)(e - s));
			if (e[-1] != '\n')
				puts_(&b, "\n");
		}
	}
	putf(&b, "%s:%s\n", user, h);
	free(old);
	Path tmp;
	struct stat st;
	int have = !stat(file, &st);
	if (b.bad || snprintf(tmp, sizeof tmp, "%s.new", file) >= PATH_MAX)
		return 1;
	unlink(tmp);
	int fd = open(tmp, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
	/* keep owner and mode, so that the service can still read it */
	if (fd < 0 || (have && (fchown(fd, st.st_uid, st.st_gid) || fchmod(fd, st.st_mode & 0777))) ||
	    write_all(fd, b.p, b.n) || fsync(fd) || close(fd) || rename(tmp, file)) {
		perror("minidav: cannot write the users file");
		unlink(tmp);
		return 1;
	}
	free(b.p);
	fprintf(stderr, "Saved.\n");
	return 0;
}

#ifndef MINIDAV_NO_MAIN
int main(int argc, char **argv)
{
	int lfd[MAX_LISTEN], nl = 0, o;
	const char *spec[MAX_LISTEN];
	if (argc == 4 && !strcmp(argv[1], "passwd"))
		return cmd_passwd(argv[2], argv[3]);
	while ((o = getopt(argc, argv, "l:d:u:vV")) != -1) {
		if (o == 'l' && nl < MAX_LISTEN)
			spec[nl++] = optarg;
		else if (o == 'd')
			g_data = optarg;
		else if (o == 'u')
			g_users = optarg;
		else if (o == 'v')
			g_verbose = 1;
		else if (o == 'V')
			return puts("minidav " VERSION) < 0;
		else
			goto usage;
	}
	if (optind != argc || !nl || !g_data || !g_users)
		goto usage;
	umask(077);
	if (access(g_data, R_OK | W_OK | X_OK)) {
		fprintf(stderr, "minidav: cannot use %s: %s\n", g_data, strerror(errno));
		return 1;
	}
	for (int i = 0; i < nl; i++)
		if ((lfd[i] = listen_on(spec[i])) < 0)
			return 1;
	struct sigaction sa = {.sa_handler = on_signal};
	sigaction(SIGTERM, &sa, NULL);
	sigaction(SIGINT, &sa, NULL);
	signal(SIGPIPE, SIG_IGN);
	return serve(lfd, nl);
usage:
	fprintf(stderr, "minidav " VERSION " - small CalDAV/CardDAV server\n"
			"usage: minidav -l ADDRESS:PORT -d DATA_DIR -u USERS_FILE [-v]\n"
			"       minidav passwd USERS_FILE USER    add a user or change a password\n");
	return 2;
}
#endif
