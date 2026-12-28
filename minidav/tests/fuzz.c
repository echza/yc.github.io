/* clang -g -O1 -fsanitize=fuzzer,address,undefined tests/fuzz.c -lcrypt -o fuzz */
#define MINIDAV_NO_MAIN
#include "../src/minidav.c"

int LLVMFuzzerTestOneInput(const uint8_t *d, size_t n)
{
	/* first byte: what to test; a NUL separates filter and data */
	if (n < 2)
		return 0;
	char *s = malloc(n);
	memcpy(s, d + 1, n - 1);
	s[n - 1] = 0;
	size_t len = n - 1, out;
	if (d[0] % 3 == 0) {
		unchunk(s, len, &out);
	} else if (d[0] % 3 == 1) {
		static Conn c;
		put(&c.in, s, len);
		put(&c.in, "\r\n\r\n", 4);
		char *e = memmem(c.in.p, c.in.n, "\r\n\r\n", 4);
		parse_head(&c, (size_t)(e - c.in.p) + 4);
		Res r;
		resolve(c.q.target, "alice", &r);
		c.in.n = 0;
	} else {
		size_t k = strlen(s);
		Xml x;
		Node *f = xparse(&x, s, k);
		if (k < len) {
			const char *v = s + k + 1;
			size_t vl = len - k - 1;
			data_ok(v, vl, 0);
			if (f) {
				comp_match(f, v, v + vl);
				card_match(f, v, vl);
			}
		}
		xfree(&x);
	}
	free(s);
	return 0;
}
