import fcntl
import os
import pty
import select
import struct
import subprocess
import sys
import termios
import time

SERVER = "tester@10.89.1.10"
GATEWAY = "tester@10.89.1.30"
INTERFACE = "eth0"
CLIENT_ADDRESS = "10.89.1.20/24"
ROAMED_ADDRESS = "10.89.1.21/24"
QUIT_KEYS = "\x1e."
INTERRUPT = "\x03"
FRAME_START = b"\x1b[?2026h"
RECONNECTING = "connection lost, reconnecting"
SLOW_LINK = "delay 100ms 20ms loss 5% rate 1mbit"


class Terminal:
    def __init__(self, *command, rows=30, cols=100):
        self.output = b""
        self.mark = 0
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            set_size(0, rows, cols)
            os.execvp(command[0], command)

    def pump(self, timeout):
        ready, _, _ = select.select([self.fd], [], [], timeout)
        if not ready:
            return True
        try:
            data = os.read(self.fd, 65536)
        except OSError:
            return False
        self.output += data
        return bool(data)

    def expect(self, text, timeout=20):
        deadline = time.monotonic() + timeout
        wanted = text.encode()
        while wanted not in self.output[self.mark :]:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not self.pump(remaining):
                if wanted in self.output[self.mark :]:
                    break
                tail = self.output[-400:].decode(errors="replace")
                raise AssertionError(f"did not see {text!r} within {timeout}s, last output: {tail!r}")
        return time.monotonic()

    def saw(self, text):
        return text.encode() in self.output

    def send(self, keys):
        self.mark = len(self.output)
        os.write(self.fd, keys.encode())

    def run(self, command, marker, timeout=20):
        self.send(command + "\r")
        return self.expect(marker, timeout)

    def resize(self, rows, cols):
        set_size(self.fd, rows, cols)

    def frames(self):
        return self.output.count(FRAME_START)

    def wait(self, timeout=10):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.pump(0.1)
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                return os.waitstatus_to_exitcode(status)
        raise AssertionError("the client did not exit")


def set_size(fd, rows, cols):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def shell(command, check=True):
    return subprocess.run(command, shell=True, check=check, capture_output=True, text=True)


def link(rule=None):
    shell(f"tc qdisc del dev {INTERFACE} root", check=False)
    if rule:
        shell(f"tc qdisc add dev {INTERFACE} root netem {rule}")


def servers_running():
    return shell(f"ssh {SERVER} pgrep -fc \"'^afar server'\"", check=False).stdout.strip() or "0"


def assert_no_server_left():
    deadline = time.monotonic() + 5
    while servers_running() != "0":
        if time.monotonic() > deadline:
            raise AssertionError("an afar server is still running on the host")
        time.sleep(0.2)


def open_session(*options, destination=SERVER):
    session = Terminal("afar", *options, destination)
    session.run("echo ready-$((1000+1))", "ready-1001")
    return session


def close_session(session):
    session.run("exit", "afar: session ended")
    assert session.wait() == 0
    assert_no_server_left()


def basic():
    session = open_session()
    session.run("echo $(uname -s)-$((40+2))", "Linux-42")
    close_session(session)
    return "logged in over ssh, ran a command, exit ended the server"


def quit_key():
    session = open_session()
    session.send(QUIT_KEYS)
    session.expect("afar: session closed")
    assert session.wait() == 0
    assert_no_server_left()
    return "Ctrl-^ . closed the session and the server"


def resize():
    session = open_session()
    session.resize(40, 120)
    session.run("echo size-$(stty size | tr ' ' x)", "size-40x120")
    close_session(session)
    return "the remote shell saw the new size 40x120"


def interrupt_latency(session, marker):
    session.send("yes flood-of-output\r")
    session.expect("flood-of-output")
    time.sleep(3)
    started = time.monotonic()
    session.send(INTERRUPT)
    session.send(f"echo {marker}-$((2000+2))\r")
    return session.expect(f"{marker}-2002", timeout=60) - started


def slow_link():
    link(SLOW_LINK)
    try:
        session = open_session()
        afar_seconds = interrupt_latency(session, "afar")
        frames = session.frames()
        close_session(session)

        plain = Terminal("ssh", "-tt", SERVER)
        plain.run("echo ready-$((1000+1))", "ready-1001")
        ssh_seconds = interrupt_latency(plain, "ssh")
        plain.send("exit\r")
        plain.wait()
    finally:
        link()
    assert afar_seconds < 5, f"Ctrl-C took {afar_seconds:.1f}s to show on a slow link"
    return (
        f"{SLOW_LINK} in both directions: Ctrl-C during a flood showed after {afar_seconds:.1f}s "
        f"with afar ({frames} frames) and {ssh_seconds:.1f}s with plain ssh"
    )


def drop():
    session = open_session()
    link("loss 100%")
    try:
        session.expect(RECONNECTING, timeout=30)
    finally:
        link()
    session.mark = len(session.output)
    session.expect(FRAME_START.decode(), timeout=30)
    session.run("echo back-$((3000+3))", "back-3003", timeout=30)
    close_session(session)
    return "the client showed the reconnecting notice and resumed the session after the outage"


def roam():
    session = open_session()
    shell(f"ip addr add {ROAMED_ADDRESS} dev {INTERFACE}")
    shell(f"ip addr del {CLIENT_ADDRESS} dev {INTERFACE}")
    try:
        started = time.monotonic()
        seconds = session.run("echo roamed-$((4000+4))", "roamed-4004", timeout=30) - started
        reconnected = session.saw(RECONNECTING)
        close_session(session)
    finally:
        shell(f"ip addr add {CLIENT_ADDRESS} dev {INTERFACE}", check=False)
        shell(f"ip addr del {ROAMED_ADDRESS} dev {INTERFACE}", check=False)
    how = "after a reconnect" if reconnected else "without a reconnect"
    return f"the session continued {seconds:.1f}s after the client IP changed, {how}"


def nat():
    session = open_session("--server", "afar server --port 60001", destination=GATEWAY)
    session.run("echo nat-$((5000+5))", "nat-5005")
    close_session(session)
    return "connected through a gateway while the server reported an address the client cannot reach"


SCENARIOS = {
    "basic": basic,
    "quit": quit_key,
    "resize": resize,
    "slow": slow_link,
    "drop": drop,
    "roam": roam,
    "nat": nat,
}

if __name__ == "__main__":
    link()
    shell(f"ssh {SERVER} pkill -f \"'^afar server'\"", check=False)
    print(SCENARIOS[sys.argv[1]]())
