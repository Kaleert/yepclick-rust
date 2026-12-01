#!/usr/bin/env python3
"""Run the Java JAR and Rust binary sequentially against isolated MariaDB and Telegram fixtures."""
import argparse
import email.parser
import email.policy
import http.server
import io
import json
import os
import pathlib
import socket
import statistics
import subprocess
import tempfile
import threading
import time
import urllib.parse
import zipfile

TOKEN = "123456:fixture-token"
BOT = {"id": 123456, "is_bot": True, "first_name": "YepClick", "username": "yepclick_fixture_bot"}
ADMIN = 9000


def person(uid):
    return {"id": uid, "is_bot": False, "first_name": f"User {uid}"}


def message(uid, message_id, **values):
    return {
        "message_id": message_id,
        "date": int(time.time()),
        "from": person(uid),
        "chat": {"id": uid, "type": "private", "first_name": f"User {uid}"},
        **values,
    }


class Telegram(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.condition = threading.Condition()
        self.updates = []
        self.events = []
        self.polls = 0
        self.update_id = 1000
        self.message_id = 10000

    def push(self, uid, text=None, callback=None, **other):
        with self.condition:
            self.update_id += 1
            update_id = self.update_id
            if callback is not None:
                query = {"id": str(update_id), "from": person(uid), "chat_instance": "fixture",
                         "message": message(uid, 10, text="menu"), "data": callback}
                payload = {"callback_query": query}
            elif "pre_checkout_query" in other:
                payload = other
            else:
                payload = {"message": message(uid, update_id, **({"text": text} if text is not None else {}), **other)}
                if text and text.startswith("/"):
                    payload["message"]["entities"] = [
                        {"type": "bot_command", "offset": 0, "length": len(text.split()[0])}
                    ]
            self.updates.append({"update_id": update_id, **payload})
            start = time.perf_counter()
            self.condition.notify_all()
            return update_id, start

    def wait(self, after, predicate, timeout=10):
        with self.condition:
            deadline = time.monotonic() + timeout
            while True:
                for event in self.events[after:]:
                    if predicate(*event):
                        return event
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    tail = [(method, str(params)[:200]) for method, params, _ in self.events[after:]]
                    raise RuntimeError(f"Telegram fixture did not receive expected call. Calls seen: {tail}")
                self.condition.wait(remaining)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        super().setup()
        self.connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

    def handle(self):
        try:
            super().handle()
        except ConnectionResetError:
            pass

    def log_message(self, *args):
        pass

    def do_GET(self):
        self.handle_api({})

    def do_POST(self):
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            chunks = []
            while length := int(self.rfile.readline().split(b";", 1)[0], 16):
                chunks.append(self.rfile.read(length))
                self.rfile.read(2)
            while self.rfile.readline() not in (b"\r\n", b""):
                pass
            data = b"".join(chunks)
        else:
            data = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        content_type = self.headers.get("Content-Type", "")
        if "application/json" in content_type and data:
            params = json.loads(data)
        elif "application/x-www-form-urlencoded" in content_type:
            params = dict(urllib.parse.parse_qsl(data.decode()))
        elif "multipart/form-data" in content_type:
            params = {"bytes": len(data)}
            envelope = email.parser.BytesParser(policy=email.policy.default).parsebytes(
                f"Content-Type: {content_type}\r\n\r\n".encode() + data
            )
            for part in envelope.iter_parts():
                if part.get_param("name", header="content-disposition") != "document":
                    continue
                try:
                    with zipfile.ZipFile(io.BytesIO(part.get_payload(decode=True))) as archive:
                        params["archive_members"] = archive.namelist()
                        params["contains_users_ddl"] = (
                            "database_backup.sql" in archive.namelist()
                            and b"CREATE TABLE `users`" in archive.read("database_backup.sql")
                        )
                except (zipfile.BadZipFile, TypeError):
                    pass
        else:
            params = {}
        self.handle_api(params)

    def handle_api(self, params):
        path = urllib.parse.urlsplit(self.path)
        method = path.path.rstrip("/").split("/")[-1].casefold()
        server = self.server
        if method == "getupdates":
            offset = int(params.get("offset", dict(urllib.parse.parse_qsl(path.query)).get("offset", 0)))
            with server.condition:
                server.polls += 1
                server.condition.notify_all()
                server.condition.wait_for(lambda: any(u["update_id"] >= offset for u in server.updates), 2)
                result = [u for u in server.updates if u["update_id"] >= offset][:100]
                server.updates[:] = [u for u in server.updates if u["update_id"] >= offset]
        elif method == "getme":
            result = BOT
        elif method == "getwebhookinfo":
            result = {"url": "", "has_custom_certificate": False, "pending_update_count": 0}
        else:
            with server.condition:
                server.events.append((method, params, time.perf_counter()))
                server.message_id += 1
                mid = server.message_id
                server.condition.notify_all()
            if method in {"sendmessage", "editmessagetext", "forwardmessage", "sendinvoice", "senddocument"}:
                result = message(int(params.get("chat_id", 1)), mid, text=params.get("text", ""))
                result["from"] = BOT
            elif method == "copymessage":
                result = {"message_id": mid}
            else:
                result = True
        response = json.dumps({"ok": True, "result": result}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        try:
            self.wfile.write(response)
        except (BrokenPipeError, ConnectionResetError):
            pass


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def rss(proc):
    for line in pathlib.Path(f"/proc/{proc.pid}/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            return round(int(line.split()[1]) / 1024, 2)
    raise RuntimeError(f"Missing VmRSS for {proc.pid}")


def process_cpu(proc):
    fields = pathlib.Path(f"/proc/{proc.pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def wait_ready(proc, fixture, log):
    deadline = time.monotonic() + 40
    with fixture.condition:
        while fixture.polls == 0 and proc.poll() is None and time.monotonic() < deadline:
            fixture.condition.wait(0.2)
    if fixture.polls == 0:
        raise RuntimeError(f"Bot did not start. Log:\n{log.read_text()[-7000:]}")


def chat_is(params, uid):
    return str(params.get("chat_id")) == str(uid)


def call(fixture, uid, method, text=None, callback=None, match_text="", **other):
    after = len(fixture.events)
    _, start = fixture.push(uid, text, callback, **other)
    event = fixture.wait(after, lambda name, params, _: name == method
                        and (chat_is(params, uid) or method == "answerprecheckoutquery")
                        and match_text in params.get("text", ""))
    return (event[2] - start) * 1000, event[1]


def run_workload(fixture, proc, count, pause):
    timings = []
    for i in range(10):
        call(fixture, 100 + i, "sendmessage", "/start", match_text="ГЛОБАЛЬНАЯ КНОПКА")
        call(fixture, 100 + i, "editmessagetext", callback="click", match_text="ГЛОБАЛЬНАЯ КНОПКА")
        call(fixture, 100 + i, "sendmessage", "/top", match_text="ТОП-10")
    time.sleep(2)
    before = rss(proc)
    cpu_before = process_cpu(proc)
    readings = [before]
    methods = {"start": [], "click": [], "top": []}
    for i in range(count):
        uid = 100 + i % 10
        for label, method, text, callback, heading in [
            ("start", "sendmessage", "/start", None, "ГЛОБАЛЬНАЯ КНОПКА"),
            ("click", "editmessagetext", None, "click", "ГЛОБАЛЬНАЯ КНОПКА"),
            ("top", "sendmessage", "/top", None, "ТОП-10"),
        ]:
            started = time.perf_counter()
            ms, response = call(fixture, uid, method, text, callback, heading)
            timings.append(ms)
            methods[label].append(ms)
            markup = response["reply_markup"]
            if isinstance(markup, str):
                markup = json.loads(markup)
            assert markup["inline_keyboard"]
            time.sleep(max(0, started + pause - time.perf_counter()))
        readings.append(rss(proc))
    p95 = lambda values: round(sorted(values)[(len(values) * 95 + 99) // 100 - 1], 2)
    return {"requests": len(timings), "warm_idle_rss_mib": before,
            "max_sampled_rss_mib": max(readings), "end_rss_mib": rss(proc),
            "workload_cpu_seconds": round(process_cpu(proc) - cpu_before, 3),
            "p50_ms": round(statistics.median(timings), 2), "p95_ms": p95(timings),
            "p95_by_command_ms": {method: p95(values) for method, values in methods.items()}}


def sql(db_port, schema, query):
    return subprocess.check_output(
        ["mariadb", "--no-defaults", "-h127.0.0.1", f"-P{db_port}", "-uroot", "-sN",
         *([schema] if schema else []), "-e", query], stderr=subprocess.PIPE, text=True).strip()


def integration(fixture, db_port):
    def call_rust(uid, method, **kwargs):
        return call(fixture, uid, method, **kwargs)[1]

    call_rust(200, "sendmessage", text="/start ref_100", match_text="ГЛОБАЛЬНАЯ КНОПКА")
    call_rust(200, "sendmessage", text="/start ref_100", match_text="ГЛОБАЛЬНАЯ КНОПКА")
    assert sql(db_port, "rust_bot", "SELECT referrals_count FROM users WHERE id=100") == "1"
    call_rust(ADMIN, "sendmessage", text="/admin utm", match_text="Управление источниками")
    call_rust(ADMIN, "editmessagetext", callback="utm:add", match_text="название")
    call_rust(ADMIN, "sendmessage", text="Fixture", match_text="создан!")
    before = len(fixture.events)
    uid, _ = fixture.push(200, callback="utm:del:fixture")
    fixture.wait(before, lambda name, params, _: name == "answercallbackquery"
                 and params.get("callback_query_id") == str(uid))
    assert sql(db_port, "rust_bot", "SELECT COUNT(*) FROM utm_sources WHERE id='fixture'") == "1"
    call_rust(200, "editmessagetext", callback="casino_menu", match_text="Казино пустоты")
    call_rust(ADMIN, "sendmessage", text="/give 200 1000", match_text="Начислено")
    call_rust(200, "editmessagetext", callback="casino:100", match_text="СЛОТЫ")
    call_rust(200, "editmessagetext", callback="shop", match_text="Магазин")
    invoice = call_rust(200, "sendinvoice", callback="buy:boost")
    assert invoice["currency"] == "XTR" and invoice["prices"][0]["amount"] == 49
    checkout = dict(id="checkout", **{"from": person(200)}, currency="XTR", total_amount=49, invoice_payload="boost_buy")
    assert call_rust(200, "answerprecheckoutquery", pre_checkout_query=checkout)["ok"] is True
    checkout["total_amount"] = 1
    assert call_rust(200, "answerprecheckoutquery", pre_checkout_query=checkout)["ok"] is False
    payment = dict(currency="XTR", total_amount=49, invoice_payload="boost_buy",
                   telegram_payment_charge_id="fixture-charge", provider_payment_charge_id="")
    call_rust(200, "sendmessage", successful_payment=payment, match_text="Смазка нанесена")
    fixture.push(200, successful_payment=payment)
    call_rust(200, "sendmessage", text="/top", match_text="ТОП-10")
    assert sql(db_port, "rust_bot", "SELECT total_donated_stars FROM users WHERE id=200") == "49"
    call_rust(ADMIN, "sendmessage", text="/refund 200 fixture-charge", match_text="Возврат успешен")
    assert sql(db_port, "rust_bot", "SELECT boost_until FROM users WHERE id=200") == "0"
    call_rust(ADMIN, "sendmessage", text="/broadcast", match_text="Отправьте мне пост")
    call_rust(ADMIN, "sendmessage", text="Fixture broadcast", match_text="Управление рассылкой")
    call_rust(ADMIN, "editmessagetext", callback="bc:edit:btn", match_text="Отправьте кнопки")
    call_rust(ADMIN, "sendmessage", text="Fixture - https://example.test/", match_text="Управление рассылкой")
    call_rust(ADMIN, "sendmessage", callback="bc:start", match_text="Рассылка завершена")
    _, backup, _ = fixture.wait(0, lambda name, params, _: name == "senddocument"
                                and params.get("bytes", 0) > 200)
    assert backup.get("archive_members") == ["database_backup.sql"] and backup.get("contains_users_ddl")
    print("Rust integration passed: referral, UTM, casino, invoice, checkout, duplicate payment, refund, broadcast, backup.", flush=True)


def run_bot(kind, binary, work, db_port, count, pause):
    cwd = work / kind
    cwd.mkdir()
    fixture = Telegram()
    thread = threading.Thread(target=fixture.serve_forever, daemon=True)
    thread.start()
    url = f"http://127.0.0.1:{fixture.server_port}"
    log = cwd / "bot.log"
    if kind == "java":
        (cwd / "config.yml").write_text(f"""
server:
  port: {port()}
  address: 127.0.0.1
nyagram:
  bot-token: '{TOKEN}'
  bot-username: '{BOT["username"]}'
  mode: POLLING
  api-url: {url}
  worker-thread-count: 20
  check-updates: false
spring:
  datasource:
    url: jdbc:mariadb://127.0.0.1:{db_port}/java_bot
    username: root
    password: ''
  jpa:
    hibernate:
      ddl-auto: update
app:
  admin-id: {ADMIN}
  logs-chat-id: '{ADMIN}'
""")
        argv = ["java", "-Duser.timezone=Europe/Moscow", "-Dfile.encoding=UTF-8", "-jar", str(binary)]
        env = os.environ.copy()
    else:
        argv = [str(binary)]
        env = dict(os.environ, TELEGRAM_BOT_TOKEN=TOKEN, TELEGRAM_API_URL=url,
                   DATABASE_URL=f"mysql://root@127.0.0.1:{db_port}/rust_bot",
                   YEPCLICK_ADMIN_ID=str(ADMIN), YEPCLICK_LOGS_CHAT_ID=str(ADMIN), YEPCLICK_BACKUPS="1")
    started = time.perf_counter()
    with log.open("wb") as output:
        proc = subprocess.Popen(argv, cwd=cwd, env=env, stdout=output, stderr=subprocess.STDOUT)
        try:
            wait_ready(proc, fixture, log)
            startup = round(time.perf_counter() - started, 3)
            result = run_workload(fixture, proc, count, pause)
            result["startup_seconds"] = startup
            if kind == "rust":
                integration(fixture, db_port)
            print(f"{kind}: {json.dumps(result)}", flush=True)
            return result
        except Exception:
            print(log.read_text()[-8000:], flush=True)
            raise
        finally:
            stop(proc)
            fixture.shutdown()
            fixture.server_close()
            thread.join()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--java-jar", required=True, type=pathlib.Path)
    parser.add_argument("--rust-binary", required=True, type=pathlib.Path)
    parser.add_argument("--rounds", type=int, default=60)
    parser.add_argument("--interval-ms", type=int, default=100)
    args = parser.parse_args()
    if args.rounds < 1 or args.interval_ms < 0:
        parser.error("--rounds must be positive and --interval-ms nonnegative")
    pause = args.interval_ms / 1000
    with tempfile.TemporaryDirectory(prefix="yepclick-compare-") as tmp:
        work = pathlib.Path(tmp)
        db = work / "db"
        db_port = port()
        subprocess.run(["mariadb-install-db", "--no-defaults", f"--datadir={db}",
                        "--auth-root-authentication-method=normal", "--skip-test-db"], check=True, capture_output=True)
        with (work / "db.log").open("wb") as output:
            daemon = subprocess.Popen(["mariadbd", "--no-defaults", f"--datadir={db}",
                f"--port={db_port}", "--bind-address=127.0.0.1", f"--socket={work / 'db.sock'}",
                f"--pid-file={work / 'db.pid'}", "--skip-log-bin", "--innodb-buffer-pool-size=64M"],
                stdout=output, stderr=subprocess.STDOUT)
            try:
                deadline = time.monotonic() + 10
                while True:
                    try:
                        sql(db_port, "", "CREATE DATABASE java_bot CHARACTER SET utf8mb4; CREATE DATABASE rust_bot CHARACTER SET utf8mb4")
                        break
                    except subprocess.CalledProcessError:
                        if daemon.poll() is not None or time.monotonic() >= deadline:
                            raise RuntimeError((work / "db.log").read_text())
                        time.sleep(0.2)
                print("Running Java JAR", flush=True)
                java = run_bot("java", args.java_jar.resolve(), work, db_port, args.rounds, pause)
                # Use the exact DDL generated by the running Java JAR as input to the Rust test.
                schema = subprocess.check_output(["mariadb-dump", "--no-defaults", "-h127.0.0.1",
                    f"-P{db_port}", "-uroot", "--no-data", "java_bot", "users", "utm_sources"])
                subprocess.run(["mariadb", "--no-defaults", "-h127.0.0.1", f"-P{db_port}", "-uroot",
                                "rust_bot"], input=schema, check=True)
                print("Running Rust release", flush=True)
                rust = run_bot("rust", args.rust_binary.resolve(), work, db_port, args.rounds, pause)
                print(json.dumps({"java": java, "rust": rust}, indent=2), flush=True)
            finally:
                stop(daemon)


if __name__ == "__main__":
    main()
