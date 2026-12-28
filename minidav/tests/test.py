#!/usr/bin/env python3
"""End-to-end tests. Usage: tests/test.py COMMAND..., for example
   tests/test.py src/minidav
   tests/test.py qemu-mips-static -L SYSROOT ./minidav
"""
import base64, os, re, shutil, socket, subprocess, sys, tempfile, time, unittest
import xml.etree.ElementTree as ET

CMD = sys.argv[1:]
D, C, R, S = "{DAV:}", "{urn:ietf:params:xml:ns:caldav}", "{urn:ietf:params:xml:ns:carddav}", "{http://calendarserver.org/ns/}"
NS = 'xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:R="urn:ietf:params:xml:ns:carddav" xmlns:S="http://calendarserver.org/ns/"'


def ics(uid="u1", body="DTSTART:20260105T100000Z\r\nDTEND:20260105T110000Z", comp="VEVENT", extra=""):
    return (f"BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t\r\nBEGIN:{comp}\r\nUID:{uid}\r\nDTSTAMP:20260101T000000Z\r\n"
            f"{body}\r\nSUMMARY:Toplantı & <b>\r\n{extra}END:{comp}\r\nEND:VCALENDAR\r\n").encode()


def vcf(uid="c1", fn="Ayşe Yılmaz", extra=""):
    return f"BEGIN:VCARD\r\nVERSION:3.0\r\nUID:{uid}\r\nFN:{fn}\r\nN:;{fn};;;\r\n{extra}END:VCARD\r\n".encode()


class Srv:
    def __init__(self):
        self.dir = tempfile.mkdtemp()
        self.data = os.path.join(self.dir, "data")
        self.users = os.path.join(self.dir, "users")
        os.mkdir(self.data)
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.passwd("alice", "s3cret:x")
        self.passwd("bob", "bobpw")
        self.start()

    def passwd(self, user, pw):
        subprocess.run(CMD + ["passwd", self.users, user], input=pw.encode() + b"\n", check=True, stderr=subprocess.DEVNULL)

    def start(self):
        self.log = open(os.path.join(self.dir, "log"), "ab")
        self.p = subprocess.Popen(CMD + ["-l", f"127.0.0.1:{self.port}", "-d", self.data, "-u", self.users], stderr=self.log)
        for _ in range(100):
            try:
                self.sock().close()
                return
            except OSError:
                time.sleep(0.05)
        raise SystemExit("server did not start")

    def stop(self):
        self.p.terminate()
        code = self.p.wait(10)
        self.log.close()
        return code

    def sock(self):
        return socket.create_connection(("127.0.0.1", self.port), timeout=20)


def read_reply(f, method="GET"):
    line = f.readline()
    if not line:
        return None
    code, h = int(line.split()[1]), {}
    while (l := f.readline()) not in (b"\r\n", b""):
        k, v = l.decode().split(":", 1)
        h[k.lower()] = v.strip()
    n = 0 if method == "HEAD" else int(h.get("content-length", 0))
    return code, h, f.read(n)


def auth(user="alice", pw="s3cret:x"):
    return "Basic " + base64.b64encode(f"{user}:{pw}".encode()).decode()


class T(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.s = Srv()

    @classmethod
    def tearDownClass(cls):
        code = cls.s.stop()
        with open(os.path.join(cls.s.dir, "log")) as f:
            log = f.read()
        shutil.rmtree(cls.s.dir)
        assert code == 0 and "ERROR" not in log and "runtime error" not in log, (code, log)

    def raw(self, data):
        with self.s.sock() as s:
            s.sendall(data)
            return read_reply(s.makefile("rb"))

    def req(self, method, path, body=b"", creds=("alice", "s3cret:x"), **h):
        if isinstance(body, str):
            body = body.encode()
        head = f"{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {len(body)}\r\n"
        if creds:
            head += f"Authorization: {auth(*creds)}\r\n"
        for k, v in h.items():
            head += f"{k.replace('_', '-')}: {v}\r\n"
        with self.s.sock() as s:
            s.sendall(head.encode() + b"\r\n" + body)
            return read_reply(s.makefile("rb"), method)

    def ms(self, method, path, body="", want=207, **h):
        """{href: {status: {tag: element}}} plus the sync token"""
        code, _, b = self.req(method, path, body, **h)
        self.assertEqual(code, want, b)
        root, out = ET.fromstring(b), {}
        for r in root.findall(D + "response"):
            e = out[r.find(D + "href").text] = {}
            if r.find(D + "status") is not None:
                e["gone"] = int(r.find(D + "status").text.split()[1])
            for ps in r.findall(D + "propstat"):
                st = int(ps.find(D + "status").text.split()[1])
                e.setdefault(st, {}).update({x.tag: x for x in ps.find(D + "prop")})
        self.token = root.findtext(D + "sync-token")
        return out

    def cal(self, name, card=False):
        t = "<collection/>" + ("<R:addressbook/>" if card else "<C:calendar/>")
        code, _, b = self.req("MKCOL", f"/alice/{name}/", f"<mkcol {NS}><set><prop><resourcetype>{t}</resourcetype>"
                              f"<displayname>{name}</displayname></prop></set></mkcol>")
        self.assertEqual(code, 201, b)
        return f"/alice/{name}/"

    # ---- login

    def test_login(self):
        code, h, _ = self.req("PROPFIND", "/", creds=None)
        self.assertEqual(code, 401)
        self.assertIn("Basic", h["www-authenticate"])
        self.assertEqual(self.req("GET", "/")[0], 200)
        self.assertEqual(self.req("GET", "/bob/")[0], 403)
        self.assertEqual(self.req("GET", "/bob/", creds=("bob", "bobpw"))[0], 200)
        self.assertEqual(self.req("PUT", "/bob/calendar/x.ics", ics())[0], 403)

    def test_zz_lockout_and_password_change(self):
        codes = [self.req("GET", "/", creds=("bob", f"no{i}"))[0] for i in range(7)]
        self.assertEqual(codes, [401] * 5 + [429] * 2)
        self.assertEqual(self.req("GET", "/")[0], 200, "a known login keeps working")
        self.s.passwd("alice", "new")
        self.assertNotEqual(self.req("GET", "/")[0], 200, "the old password must stop working")
        self.s.stop(), self.s.start()
        self.assertEqual(self.req("GET", "/")[0], 401)
        self.assertEqual(self.req("GET", "/", creds=("alice", "new"))[0], 200)
        self.assertEqual(self.req("GET", "/", creds=("nobody", "x"))[0], 401)
        self.s.passwd("alice", "s3cret:x")
        self.assertEqual(self.req("GET", "/")[0], 200)
        self.assertEqual(oct(os.stat(self.s.users).st_mode)[-3:], "600")

    # ---- discovery

    def test_discovery(self):
        for k in "caldav", "carddav":
            code, h, _ = self.req("PROPFIND", f"/.well-known/{k}", creds=None)
            self.assertEqual((code, h["location"]), (301, "/"))
        r = self.ms("PROPFIND", "/", f"<propfind {NS}><prop><current-user-principal/></prop></propfind>", Depth=0)
        self.assertEqual(r["/"][200][D + "current-user-principal"][0].text, "/alice/")
        r = self.ms("PROPFIND", "/alice/", f"<propfind {NS}><prop><C:calendar-home-set/><R:addressbook-home-set/>"
                    "<foo xmlns='urn:x'/></prop></propfind>", Depth=0)["/alice/"]
        self.assertEqual(r[200][C + "calendar-home-set"][0].text, "/alice/")
        self.assertEqual(r[200][R + "addressbook-home-set"][0].text, "/alice/")
        self.assertIn("{urn:x}foo", r[404])
        r = self.ms("PROPFIND", "/alice/", f"<propfind {NS}><prop><resourcetype/><displayname/></prop></propfind>", Depth=1)
        self.assertIsNotNone(r["/alice/calendar/"][200][D + "resourcetype"].find(C + "calendar"))
        self.assertIsNotNone(r["/alice/contacts/"][200][D + "resourcetype"].find(R + "addressbook"))
        self.assertIn("calendar-access", self.req("OPTIONS", "/")[1]["dav"])
        self.ms("PROPFIND", "/alice/", "", Depth=1)
        self.ms("PROPFIND", "/alice/", f"<propfind {NS}><propname/></propfind>", Depth=1)

    # ---- collections and items

    def test_mkcalendar_props(self):
        body = (f'<C:mkcalendar {NS}><set><prop><displayname>İş &amp; Ev</displayname><C:supported-calendar-component-set>'
                '<C:comp name="VTODO"/></C:supported-calendar-component-set><A:calendar-color xmlns:A="http://apple.com/ns/ical/">'
                '#FF0000FF</A:calendar-color></prop></set></C:mkcalendar>')
        self.assertEqual(self.req("MKCALENDAR", "/alice/i%C5%9F%20list/", body)[0], 201)
        self.assertEqual(self.req("MKCALENDAR", "/alice/i%C5%9F%20list/", body)[0], 405)
        color = "{http://apple.com/ns/ical/}calendar-color"
        r = self.ms("PROPFIND", "/alice/i%C5%9F%20list/", "", Depth=0)["/alice/i%C5%9F%20list/"][200]
        self.assertEqual((r[D + "displayname"].text, r[color].text), ("İş & Ev", "#FF0000FF"))
        q = f"<propfind {NS}><prop><C:supported-calendar-component-set/></prop></propfind>"
        r = self.ms("PROPFIND", "/alice/i%C5%9F%20list/", q, Depth=0)["/alice/i%C5%9F%20list/"][200]
        self.assertEqual([x.get("name") for x in r[C + "supported-calendar-component-set"]], ["VTODO"])
        up = f"<propertyupdate {NS}><set><prop><displayname>a\tb\\n\nc</displayname></prop></set><remove><prop>" \
             "<A:calendar-color xmlns:A='http://apple.com/ns/ical/'/></prop></remove></propertyupdate>"
        self.assertEqual(len(self.ms("PROPPATCH", "/alice/i%C5%9F%20list/", up)["/alice/i%C5%9F%20list/"][200]), 2)
        r = self.ms("PROPFIND", "/alice/i%C5%9F%20list/", "", Depth=0)["/alice/i%C5%9F%20list/"][200]
        self.assertEqual(r[D + "displayname"].text, "a\tb\\n\nc")
        self.assertNotIn(color, r)
        up = f"<propertyupdate {NS}><set><prop><displayname>no</displayname><getetag>x</getetag></prop></set></propertyupdate>"
        r = self.ms("PROPPATCH", "/alice/i%C5%9F%20list/", up)["/alice/i%C5%9F%20list/"]
        self.assertEqual((list(r[424]), list(r[403])), ([D + "displayname"], [D + "getetag"]))
        self.assertEqual(self.req("DELETE", "/alice/i%C5%9F%20list/")[0], 204)
        self.assertEqual(self.req("DELETE", "/alice/i%C5%9F%20list/")[0], 404)
        self.assertEqual(self.req("DELETE", "/alice/")[0], 403)
        self.assertEqual(self.req("MKCOL", "/alice/plain/")[0], 403)

    def test_items(self):
        c = self.cal("items")
        data = ics()
        code, h, _ = self.req("PUT", c + "a@b.ics", data, If_None_Match="*")
        self.assertEqual(code, 201)
        e1 = h["etag"]
        self.assertEqual(self.req("PUT", c + "a@b.ics", data, If_None_Match="*")[0], 412)
        code, h, b = self.req("GET", c + "a@b.ics")
        self.assertEqual((code, b, h["etag"]), (200, data, e1))
        self.assertIn("text/calendar", h["content-type"])
        self.assertEqual(self.req("HEAD", c + "a@b.ics")[1]["content-length"], str(len(data)))
        self.assertEqual(self.req("GET", c + "a@b.ics", If_None_Match=e1)[0], 304)
        code, h, _ = self.req("PUT", c + "a@b.ics", data, If_Match=e1)
        self.assertEqual(code, 204)
        self.assertNotEqual(h["etag"], e1)
        self.assertEqual(self.req("PUT", c + "a@b.ics", data, If_Match=e1)[0], 412)
        self.assertEqual(self.req("DELETE", c + "a@b.ics", If_Match=e1)[0], 412)
        self.assertEqual(self.req("PUT", c + "none.ics", data, If_Match="*")[0], 412)
        self.assertEqual(self.req("DELETE", c + "a@b.ics", If_Match=h["etag"])[0], 204)
        self.assertEqual(self.req("GET", c + "a@b.ics")[0], 404)
        self.assertEqual(self.req("PUT", "/alice/missing/a.ics", data)[0], 409)

    def test_bad_data(self):
        c, a = self.cal("bad"), self.cal("badcard", True)
        for b in b"", b"hello", vcf(), b"\xff" + ics(), ics()[:-20], ics() + ics(), b"BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n":
            self.assertEqual(self.req("PUT", c + "x.ics", b)[0], 403, b[:30])
        self.assertEqual(self.req("PUT", a + "x.vcf", ics())[0], 403)
        self.assertEqual(self.req("PUT", a + "x.vcf", vcf())[0], 201)

    def test_paths(self):
        c = self.cal("paths")
        for p in ("..%2f..%2fusers", "%2e%2e", ".props", ".log", ".tmp", "a%00b", "a%2fb", "%zz", "a%0ab", "%ff", "x" * 250, "a/b"):
            self.assertEqual(self.req("PUT", c + p, ics())[0], 404, p)
            self.assertIn(self.req("GET", c + p)[0], (400, 404), p)
        for p in ("/alice/../bob/calendar/", "/../../etc/passwd", "//etc/passwd", "/alice/calendar/../../bob/"):
            self.assertIn(self.req("GET", p)[0], (403, 404), p)

    # ---- reports

    def sync(self, c, token="", want=207):
        return self.ms("REPORT", c, f"<sync-collection {NS}><sync-token>{token}</sync-token><sync-level>1</sync-level>"
                       "<prop><getetag/></prop></sync-collection>", want=want)

    def test_sync(self):
        c = self.cal("sync")
        self.assertEqual(self.sync(c), {})
        t0 = self.token
        for i in range(3):
            self.req("PUT", f"{c}{i}.ics", ics(f"u{i}"))
        self.assertEqual(sorted(self.sync(c, t0)), [f"{c}{i}.ics" for i in range(3)])
        t1 = self.token
        self.assertEqual(self.sync(c, t1), {})
        self.req("PUT", c + "1.ics", ics("u1"))
        self.req("PUT", c + "1.ics", ics("u1"))
        self.req("DELETE", c + "2.ics")
        r = self.sync(c, t1)
        self.assertEqual(sorted(r), [c + "1.ics", c + "2.ics"])
        self.assertEqual(r[c + "2.ics"]["gone"], 404)
        tag = f"<propfind {NS}><prop><S:getctag/><sync-token/></prop></propfind>"
        p = self.ms("PROPFIND", c, tag, Depth=0)[c][200]
        self.assertEqual({p[S + "getctag"].text, p[D + "sync-token"].text}, {self.sync(c) and self.token})
        for bad in "data:,0123456789abcdef-1", "nonsense", re.sub(r"\d+$", "999", t1):
            code, _, b = self.req("REPORT", c, f"<sync-collection {NS}><sync-token>{bad}</sync-token><prop/></sync-collection>")
            self.assertEqual(code, 403)
            self.assertIn(b"valid-sync-token", b)
        self.req("DELETE", c), self.cal("sync")
        self.assertEqual(self.req("REPORT", c, f"<sync-collection {NS}><sync-token>{t1}</sync-token><prop/></sync-collection>")[0], 403)

    def test_sync_log_trim_and_damage(self):
        c, d = self.cal("trim"), os.path.join(self.s.data, "alice", "trim", ".log")
        self.req("PUT", c + "0.ics", ics())
        self.sync(c)
        old = self.token
        with open(d) as f:
            head = f.readline().strip()
        with open(d, "w") as f:
            f.write(head + "\n" + "0.ics\n" * 20000)
        self.req("PUT", c + "new.ics", ics("n"))
        self.assertLess(os.path.getsize(d), 70000)
        self.assertEqual(self.req("REPORT", c, f"<sync-collection {NS}><sync-token>{old}</sync-token><prop/></sync-collection>")[0], 403)
        self.assertEqual(len(self.sync(c)), 2)
        t = self.token
        self.assertTrue(t.endswith("-20001"), t)
        with open(d, "a") as f:
            f.write("torn")  # power cut in the middle of a line
        self.req("PUT", c + "after.ics", ics("z"))
        self.assertIn(c + "after.ics", self.sync(c, t))
        for junk in b"", b"\0\0\0\0\0\0\0\0", b"junk\n":
            with open(d, "wb") as f:
                f.write(junk)
            self.assertEqual(len(self.sync(c)), 3)
            t = self.token
            self.req("PUT", c + "0.ics", ics())
            self.assertEqual(list(self.sync(c, t)), [c + "0.ics"])

    def test_multiget(self):
        c, a = self.cal("mg"), self.cal("mgc", True)
        self.req("PUT", c + "x%20y.ics", ics())
        self.req("PUT", a + "p.vcf", vcf())
        r = self.ms("REPORT", c, f"<C:calendar-multiget {NS}><prop><getetag/><C:calendar-data/></prop><href>{c}x%20y.ics</href>"
                    f"<href>http://h:1{c}x%20y.ics</href><href>{c}no.ics</href><href>/bob/calendar/x.ics</href><href>&lt;</href></C:calendar-multiget>")
        self.assertEqual(r[c + "x%20y.ics"][200][C + "calendar-data"].text.encode(), ics())
        self.assertEqual([r[k]["gone"] for k in (c + "no.ics", "/bob/calendar/x.ics", "<")], [404] * 3)
        r = self.ms("REPORT", a, f"<R:addressbook-multiget {NS}><prop><R:address-data/></prop><href>{a}p.vcf</href></R:addressbook-multiget>")
        self.assertEqual(r[a + "p.vcf"][200][R + "address-data"].text.encode(), vcf())

    def query(self, c, inner):
        r = self.ms("REPORT", c, f'<C:calendar-query {NS}><prop><getetag/></prop><C:filter><C:comp-filter name="VCALENDAR">'
                    f'{inner}</C:comp-filter></C:filter></C:calendar-query>', Depth=1)
        return {k[len(c):-4] for k in r}

    def test_calendar_query(self):
        c = self.cal("query")
        items = {
            "jan": ics(body="DTSTART:20260105T100000Z\r\nDTEND:20260105T110000Z"),
            "dur": ics(body="DTSTART:20260105T100000Z\r\nDURATION:P30D"),
            "day": ics(body="DTSTART;VALUE=DATE:20260610"),
            "zone": ics(body='DTSTART;TZID="A:B":20260610T230000\r\nDTEND;TZID="A:B":20260610T233000'),
            "ever": ics(body="DTSTART:20200101T100000Z\r\nDTEND:20200101T110000Z\r\nRRULE:FREQ=WEEKLY"),
            "done": ics(body="DTSTART:20200101T100000Z\r\nDTEND:20200101T110000Z\r\nRRULE:FREQ=WEEKLY;UNTIL=20210101T000000Z"),
            "late": ics(body="DTSTART:20270101T100000Z\r\nRRULE:FREQ=WEEKLY"),
            "rdate": ics(body="DTSTART:20200101T100000Z\r\nRDATE:20260610T100000Z"),
            "todo": ics(comp="VTODO", body="SUMMARY:x"),
            "due": ics(comp="VTODO", body="DUE:20260610T100000Z\r\nCOMPLETED:20260101T000000Z"),
            "alarm": ics(body="DTSTART:20260105T100000Z", extra="BEGIN:VALARM\r\nTRIGGER:-PT5M\r\nDURATION:P900D\r\nEND:VALARM\r\n"),
        }
        for k, v in items.items():
            self.assertEqual(self.req("PUT", f"{c}{k}.ics", v)[0], 201, k)
        june = '<C:time-range start="20260601T000000Z" end="20260701T000000Z"/>'
        ev, td = '<C:comp-filter name="VEVENT">%s</C:comp-filter>', '<C:comp-filter name="VTODO">%s</C:comp-filter>'
        self.assertEqual(self.query(c, ""), set(items))
        self.assertEqual(self.query(c, ev % june), {"day", "zone", "ever", "rdate"})
        self.assertEqual(self.query(c, ev % '<C:time-range start="20260110T000000Z" end="20260111T000000Z"/>'), {"dur", "ever", "rdate"})
        self.assertEqual(self.query(c, ev % '<C:time-range start="20260601T000000Z"/>'), {"day", "zone", "ever", "rdate", "late"})
        self.assertEqual(self.query(c, td % june), {"todo", "due"})
        self.assertEqual(self.query(c, td % '<C:prop-filter name="COMPLETED"><C:is-not-defined/></C:prop-filter>'), {"todo"})
        self.assertEqual(self.query(c, '<C:comp-filter name="VEVENT"><C:is-not-defined/></C:comp-filter>'), {"todo", "due"})
        self.assertEqual(self.query(c, ev % '<C:comp-filter name="VALARM"/>'), {"alarm"})
        self.assertEqual(self.query(c, ev % '<C:prop-filter name="UID"><C:text-match>U1</C:text-match></C:prop-filter>'), set(items) - {"todo", "due"})
        self.assertEqual(self.query(c, ev % '<C:prop-filter name="UID"><C:text-match negate-condition="yes">u1</C:text-match></C:prop-filter>'), set())

    def test_card_query(self):
        a = self.cal("cq", True)
        self.req("PUT", a + "a.vcf", vcf("a", "Ali Veli", "item1.EMAIL;TYPE=home:ali@exam\r\n ple.org\r\n"))
        self.req("PUT", a + "b.vcf", vcf("b", "Zed"))

        def q(inner, test="anyof", tail=""):
            r = self.ms("REPORT", a, f'<R:addressbook-query {NS}><prop><getetag/></prop><R:filter test="{test}">{inner}</R:filter>{tail}</R:addressbook-query>', Depth=1)
            return {k[len(a):] for k in r}
        fn = '<R:prop-filter name="FN"><R:text-match match-type="%s">%s</R:text-match></R:prop-filter>'
        mail = '<R:prop-filter name="EMAIL"><R:text-match>EXAMPLE.org</R:text-match></R:prop-filter>'
        self.assertEqual(q(""), {"a.vcf", "b.vcf"})
        self.assertEqual(q(mail), {"a.vcf"})
        self.assertEqual(q(fn % ("starts-with", "ali")), {"a.vcf"})
        self.assertEqual(q(fn % ("ends-with", "ali")), set())
        self.assertEqual(q(fn % ("equals", "zed")), {"b.vcf"})
        self.assertEqual(q(mail + fn % ("equals", "zed")), {"a.vcf", "b.vcf"})
        self.assertEqual(q(mail + fn % ("equals", "zed"), "allof"), set())
        self.assertEqual(q('<R:prop-filter name="EMAIL"><R:is-not-defined/></R:prop-filter>'), {"b.vcf"})
        self.assertEqual(len(q("", tail="<R:limit><R:nresults>1</R:nresults></R:limit>")), 2)  # one hit and the 507 marker

    def test_xml(self):
        ok = [f"<?xml version='1.0'?><!-- c --><propfind {NS}><prop><getetag/></prop></propfind>\n",
              "<a:propfind xmlns:a='DAV:'><a:prop><b xmlns=''/><![CDATA[x]]>&#x20;&#233;</a:prop></a:propfind>"]
        bad = ["<", "<propfind", "<propfind xmlns='DAV:'>", "<x:propfind/>", "<propfind xmlns='DAV:'/>x", "<propfind xmlns='DAV:'>&foo;</propfind>",
               "<!DOCTYPE a [<!ENTITY e 'x'>]><propfind xmlns='DAV:'/>", "<propfind xmlns='DAV:'>&#0;</propfind>", "<a><b></a></b>", "<propfind xmlns='DAV:' x=&/>",
               "<propfind xmlns='DAV:'>" + "<a>" * 100000, "<a:b:c xmlns:a='DAV:'/>", "<wrong xmlns='DAV:'/>"]
        for b in ok:
            self.ms("PROPFIND", "/", b, Depth=0)
        for b in bad:
            self.assertEqual(self.req("PROPFIND", "/", b, Depth=0)[0], 400, b[:60])
        self.assertEqual(self.req("REPORT", "/alice/", f"<principal-match {NS}/>")[0], 403)

    # ---- HTTP

    def test_http(self):
        A = f"Authorization: {auth()}\r\n".encode()
        for b, want in [(b"GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx", 400), (b"garbage\r\n\r\n", 400),
                        (b"GET / HTTP/1.1\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n", 400),
                        (b"GET / HTTP/1.1\r\nContent-Length: -1\r\n\r\n", 400), (b"GET / HTTP/1.1\r\nA : b\r\n\r\n", 400),
                        (b"GET / HTTP/1.1\r\n folded\r\n\r\n", 400), (b"GET / HTTP/2.0\r\n\r\n", 400),
                        (b"PUT / HTTP/1.1\r\nContent-Length: 99999999999\r\n\r\n", 413), (b"GET / HTTP/1.1\r\nX: " + b"y" * 20000, 431),
                        (b"GET / HTTP/1.1\r\n" + b"A: b\r\n" * 70 + b"\r\n", 431), (b"PUT / HTTP/1.1\r\nContent-Length: 4000000\r\n\r\n", 401),
                        (b"BREW / HTTP/1.1\r\n" + A + b"\r\n", 501),
                        (b"PUT /alice/calendar/x HTTP/1.1\r\n" + A + b"Transfer-Encoding: chunked\r\n\r\nzz\r\n", 400),
                        (b"PUT /alice/calendar/x HTTP/1.1\r\n" + A + b"Transfer-Encoding: chunked\r\n\r\nffffffffff\r\n", 413)]:
            self.assertEqual(self.raw(b)[0], want, b[:70])

    def test_keepalive_chunked_pipelined(self):
        c = self.cal("chunk")
        d = ics()
        A = f"Authorization: {auth()}\r\n".encode()
        chunks = b"".join(b"%x;ext=1\r\n%s\r\n" % (len(p), p) for p in (d[:7], d[7:50], d[50:])) + b"0\r\nTrailer: 1\r\n\r\n"
        put = b"PUT " + c.encode() + b"c.ics HTTP/1.1\r\n" + A + b"Transfer-Encoding: chunked\r\n\r\n" + chunks
        get = b"GET " + c.encode() + b"c.ics HTTP/1.1\r\n" + A + b"\r\n"
        with self.s.sock() as s:
            f = s.makefile("rb")
            s.sendall(put + get + get)
            self.assertEqual([read_reply(f)[i] for i in (0,)] + [read_reply(f)[2] for _ in "12"], [201, d, d])
            for b in put[:300], put[300:]:  # split anywhere
                s.sendall(b)
                time.sleep(0.05)
            self.assertEqual(read_reply(f)[0], 204)
            for b in get:
                s.sendall(bytes([b]))
            self.assertEqual(read_reply(f)[2], d)
            s.sendall(b"PUT " + c.encode() + b"e.ics HTTP/1.1\r\n" + A + b"Expect: 100-continue\r\nContent-Length: %d\r\n\r\n" % len(d))
            self.assertEqual(f.readline(), b"HTTP/1.1 100 Continue\r\n")
            f.readline()
            s.sendall(d)
            self.assertEqual(read_reply(f)[0], 201)
            s.sendall(b"GET / HTTP/1.0\r\n" + A + b"\r\n")
            self.assertEqual(read_reply(f)[0], 200)
            self.assertEqual(f.read(), b"")

    def test_many_connections(self):
        idle = [self.s.sock() for _ in range(60)]
        self.assertEqual(self.req("GET", "/")[0], 200)
        for s in idle:
            s.close()

    def test_restart_keeps_everything(self):
        c = self.cal("keep")
        _, h, _ = self.req("PUT", c + "a.ics", ics())
        self.sync(c)
        t = self.token
        self.assertEqual(self.s.stop(), 0)
        self.s.start()
        self.assertEqual(self.req("GET", c + "a.ics")[1]["etag"], h["etag"])
        self.assertEqual(self.sync(c, t), {})

    def test_large(self):
        a = self.cal("big", True)
        d = vcf(extra="PHOTO;ENCODING=b:" + "A" * 3_000_000 + "\r\n")
        self.assertEqual(self.req("PUT", a + "p.vcf", d)[0], 201)
        self.assertEqual(self.req("GET", a + "p.vcf")[2], d)


if __name__ == "__main__":
    if not CMD:
        sys.exit(__doc__)
    unittest.main(argv=sys.argv[:1], verbosity=1)
