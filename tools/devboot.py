#!/usr/bin/env python3
"""Serial console that puts the current image on the board at every reset.

Keep an SD card in the board. When U-Boot starts, this stops its autoboot, has
it fetch the image over TFTP, writes it to the SD card and resets. An image
already written in this session is booted as it is. With --no-write it never
writes the card, and U-Boot boots what the card has. The rest of the time this
is a plain console. Ctrl-T power-cycles the SoC through the board's management
controller, or turns it on if it is off, and Ctrl-] leaves.

With --run it is a command instead: it runs a line in the board's shell, prints
the output and ends. It goes through the console that is open, if there is one,
so both can be used at once.
"""

import argparse
import errno
import hashlib
import os
import re
import select
import socket
import struct
import subprocess
import sys
import termios
import threading
import time
import tty

BLOCK = 512
# The backup partition table at the end of the disk, which nothing reads while
# the primary one is intact.
BACKUP_GPT = 33 * BLOCK
LOAD_ADDRESS = 0x90000000
# U-Boot's number for the SD slot. The eMMC is 0.
SD_DEVICE = 1
FILE_NAME = "scarlet.img"
# Where macOS's own TFTP server, if it has the port, finds the image.
SYSTEM_ROOT = "/private/tftpboot"
SYSTEM_DIRECTORY = "scarlet"

AUTOBOOT = re.compile(rb"Hit any key to stop autoboot")
PROMPT = re.compile(rb"(?:^|[\r\n])=> $")
WRITTEN = re.compile(rb"written-([0-9a-f]+)")
STEP_TIMEOUT = 120
QUIT = b"\x1d"
RESET = b"\x14"

ROOT = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
# Where a running console takes keys and repeats the board's output.
SOCKET = os.path.join(ROOT, ".scarlet", "devboot.sock")

# The console asks for a login; root has no password there.
LOGIN = re.compile(rb"(?:^|[\r\n])login: ")
PASSWORD = re.compile(rb"Password: ")
INCORRECT = re.compile(rb"Login incorrect")
# The shell's greeting, or its prompt when other output has torn the greeting
# apart.
SHELL = re.compile(rb"Enter 'exit' to quit|[\r\n]root# ")
# A line that starts with the shell's prompt, root's or a user's.
PROMPT_LINE = re.compile(r"^(?:[a-z_][a-z0-9_-]*)?[#$] ")
PANIC = re.compile(rb"(?i)kernel panic|panicked at")
END = b"devboot-end"
# Unlike the echo of the command that prints it, the mark starts a line.
ENDED = re.compile(rb"[\r\n]" + END + rb"[\r\n]")


def say(text):
    sys.stdout.write(f"\r\n[devboot] {text}\r\n")
    sys.stdout.flush()


def load_image(path):
    """The image without the empty space at its end, in whole blocks."""
    with open(path, "rb") as file:
        data = file.read()
    if data[BLOCK : BLOCK + 8] != b"EFI PART":
        raise ValueError(f"{path} is not a GPT disk image")
    data = data[:-BACKUP_GPT].rstrip(b"\0")
    return data + bytes(-len(data) % BLOCK)


def open_serial(path):
    port = os.open(path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    tty.setraw(port, termios.TCSANOW)
    attributes = termios.tcgetattr(port)
    attributes[2] |= termios.CLOCAL | termios.CREAD
    attributes[4] = attributes[5] = termios.B115200
    termios.tcsetattr(port, termios.TCSANOW, attributes)
    return port


def controller_port(console):
    """The management controller's port: the one after the console's."""
    match = re.fullmatch(r"(.*?)(\d+)", console)
    return f"{match[1]}{int(match[2]) + 1}" if match else None


class Controller:
    """The management controller's command line."""

    def __init__(self, path):
        try:
            self.port = open_serial(path)
        except (OSError, TypeError, termios.error) as error:
            raise RuntimeError(f"cannot reach the management controller: {error}")

    def __enter__(self):
        # End a line someone may have left unfinished.
        self.command("")
        return self

    def __exit__(self, *_):
        os.close(self.port)

    def command(self, line):
        """Run a line, which ends at a line feed, and return the answer."""
        for byte in line.encode() + b"\n":
            os.write(self.port, bytes([byte]))
            time.sleep(0.005)
        answer = b""
        deadline = time.monotonic() + 1
        while time.monotonic() < deadline:
            if select.select([self.port], [], [], 0.1)[0]:
                answer += os.read(self.port, 4096)
        return answer

    def powered(self):
        match = re.search(rb"Power Status: (ON|OFF)", self.command("sompower-g"))
        if not match:
            raise RuntimeError("the management controller does not answer")
        return match[1] == b"ON"

    def set_power(self, on):
        self.command(f"sompower-s {int(on)}")


def reset_board(path):
    """Power-cycle the SoC, or turn it on if it is off."""
    try:
        with Controller(path) as controller:
            if controller.powered():
                controller.command("reboot cold")
                say("resetting the SoC")
            else:
                controller.set_power(True)
                say("the SoC was off, turning it on")
    except (OSError, RuntimeError) as error:
        say(str(error))


def set_power(path, wanted):
    """Turn the SoC on or off and return the exit status."""
    try:
        with Controller(path) as controller:
            if wanted != "status":
                controller.set_power(wanted == "on")
                time.sleep(1)
            print("on" if controller.powered() else "off")
            return 0
    except (OSError, RuntimeError) as error:
        print(f"devboot: {error}", file=sys.stderr)
        return 1


class TftpServer(threading.Thread):
    """Serves the one file, read-only."""

    def __init__(self, port):
        super().__init__(daemon=True)
        self.data = b""
        self.name = FILE_NAME
        self.socket = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        # macOS lets an ordinary user bind port 69 on the wildcard address only.
        self.socket.bind(("", port))

    def publish(self, data):
        self.data = data

    def run(self):
        while True:
            packet, client = self.socket.recvfrom(2048)
            fields = packet[2:].split(b"\0")
            if packet[:2] != b"\0\1" or len(fields) < 2:
                continue
            if fields[0] != FILE_NAME.encode():
                self.socket.sendto(b"\0\5\0\1no such file\0", client)
                continue
            names = [name.lower() for name in fields[2:-1:2]]
            options = dict(zip(names, fields[3::2]))
            threading.Thread(
                target=self.send, args=(client, options, self.data), daemon=True
            ).start()

    @staticmethod
    def send(client, options, data):
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as transfer:
            transfer.settimeout(1)
            transfer.connect(client)

            def deliver(packet, number):
                """Send until the packet's number is acknowledged."""
                for _ in range(10):
                    transfer.send(packet)
                    deadline = time.monotonic() + 1
                    while time.monotonic() < deadline:
                        try:
                            reply = transfer.recv(2048)
                        except socket.timeout:
                            break
                        if reply[:2] == b"\0\5":
                            return False
                        if reply[:4] == struct.pack("!HH", 4, number):
                            return True
                return False

            size = 512
            accepted = b""
            try:
                if b"blksize" in options:
                    size = max(8, min(int(options[b"blksize"]), 1468))
                    accepted += b"blksize\0%d\0" % size
                if b"tsize" in options:
                    accepted += b"tsize\0%d\0" % len(data)
                if b"timeout" in options:
                    accepted += b"timeout\0" + options[b"timeout"] + b"\0"
                if accepted and not deliver(b"\0\6" + accepted, 0):
                    return
                # A block shorter than the rest, empty if need be, ends the file.
                for index in range(len(data) // size + 1):
                    number = (index + 1) & 0xFFFF
                    block = data[index * size : (index + 1) * size]
                    if not deliver(struct.pack("!HH", 3, number) + block, number):
                        return
            except (OSError, ValueError):
                return


class SystemTftp:
    """Hands the file to the TFTP server this machine already runs."""

    def __init__(self):
        self.directory = os.path.join(SYSTEM_ROOT, SYSTEM_DIRECTORY)
        if not os.access(self.directory, os.W_OK):
            sys.exit(
                "devboot: this machine's own TFTP server has the port. "
                "Give devboot a directory there, once:\n"
                f'  sudo install -d -o "$USER" {self.directory}'
            )
        self.name = f"{SYSTEM_DIRECTORY}/{FILE_NAME}"

    def publish(self, data):
        path = os.path.join(self.directory, FILE_NAME)
        with open(path + ".new", "wb") as file:
            file.write(data)
        os.chmod(path + ".new", 0o644)
        os.replace(path + ".new", path)


def listen():
    """The socket other instances reach this console through."""
    os.makedirs(os.path.dirname(SOCKET), exist_ok=True)
    if os.path.exists(SOCKET):
        os.unlink(SOCKET)
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.bind(SOCKET)
    listener.listen()
    return listener


def connect():
    connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        connection.connect(SOCKET)
    except OSError:
        connection.close()
        raise
    return connection


def tftp_server(port):
    try:
        server = TftpServer(port)
    except OSError as error:
        if error.errno != errno.EADDRINUSE:
            raise
        return SystemTftp()
    server.start()
    return server


class Console:
    def __init__(self, arguments):
        self.arguments = arguments
        self.listener = listen()
        self.clients = []
        self.server = tftp_server(arguments.tftp_port)
        self.port = open_serial(arguments.port)
        self.log = open(arguments.log, "ab") if arguments.log else None
        self.recent = b""
        self.written = None
        # The running step, as a generator that yields what it waits for.
        self.step = None
        self.waiting = None
        self.deadline = 0.0

    def type(self, data):
        for byte in data:
            while True:
                try:
                    os.write(self.port, bytes([byte]))
                    break
                except BlockingIOError:
                    select.select([], [self.port], [], 1)

    def echoed(self, expected):
        """Read until the board echoes the bytes, or a second passes."""
        seen = b""
        deadline = time.monotonic() + 1
        while expected not in seen:
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([self.port], [], [], left)[0]:
                return False
            data = os.read(self.port, 4096)
            self.show(data)
            seen += data
        return True

    def command(self, text):
        """Type a command at U-Boot's prompt.

        U-Boot draws its console on the display too and loses input meanwhile,
        so each character waits for the echo of the one before.
        """
        for _ in range(3):
            if all(self.echoed_after(byte) for byte in text.encode()):
                break
            # Ctrl-C drops the damaged line for a new prompt.
            self.type(b"\x03")
            self.echoed(b"=> ")
        else:
            # Never run a damaged command; the step then times out.
            say("U-Boot loses the input")
            return
        self.recent = b""
        self.type(b"\r")

    def echoed_after(self, byte):
        self.type(bytes([byte]))
        return self.echoed(bytes([byte]))

    def update(self, digest, size):
        """Steps that write the image. Each yields the output to wait for."""
        self.type(b" ")
        yield PROMPT
        if self.arguments.board_ip:
            self.command(f"setenv ipaddr {self.arguments.board_ip}")
        else:
            self.command("setenv autoload no; dhcp")
        yield PROMPT
        # The variable keeps the echoed command from matching WRITTEN.
        self.command(
            f"tftpboot {LOAD_ADDRESS:#x} {self.arguments.host}:{self.server.name}"
            f" && mmc dev {SD_DEVICE}"
            f" && mmc write {LOAD_ADDRESS:#x} 0 {size // BLOCK:#x}"
            " && echo written-${filesize}"
        )
        yield PROMPT
        match = WRITTEN.search(self.recent)
        if not match or int(match[1], 16) != size:
            say("the image was not written; U-Boot's prompt is yours")
            return
        self.written = digest
        # Booting from here leaves Limine unable to tell which disk it came
        # from. After a reset the board boots the card as it always does.
        say("written, resetting")
        self.command("reset")

    def advance(self):
        try:
            self.waiting = next(self.step)
            self.deadline = time.monotonic() + STEP_TIMEOUT
        except StopIteration:
            self.step = self.waiting = None

    def autoboot(self):
        self.recent = b""
        if self.arguments.no_write:
            return
        try:
            data = load_image(self.arguments.image)
        except (OSError, ValueError) as error:
            say(f"{error}; booting what the card has")
            return
        digest = hashlib.sha256(data).digest()
        if digest == self.written:
            say("the card has the current image")
            return
        say(f"sending {len(data) / 1e6:.1f} MB from {self.arguments.host}")
        self.server.publish(data)
        self.step = self.update(digest, len(data))
        self.advance()

    def show(self, data):
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()
        if self.log:
            self.log.write(data)
            self.log.flush()
        for client in self.clients[:]:
            try:
                client.sendall(data)
            except OSError:
                self.clients.remove(client)
                client.close()

    def received(self, data):
        self.show(data)
        self.recent = (self.recent + data)[-4096:]
        if self.step:
            if self.waiting.search(self.recent):
                self.advance()
        elif AUTOBOOT.search(self.recent):
            self.autoboot()

    def pressed(self, keys):
        if RESET in keys:
            self.step = self.waiting = None
            self.recent = b""
            reset_board(self.arguments.controller)
        elif not self.step:
            self.type(keys)

    def run(self):
        if self.arguments.reset:
            reset_board(self.arguments.controller)
        keyboard = sys.stdin.fileno()
        inputs = [self.port, self.listener, keyboard]
        while True:
            ready, _, _ = select.select(inputs + self.clients, [], [], 1)
            if self.port in ready:
                try:
                    data = os.read(self.port, 4096)
                except BlockingIOError:
                    data = None
                if data == b"":
                    say("the serial port is gone")
                    return
                if data:
                    self.received(data)
            if self.listener in ready:
                client = self.listener.accept()[0]
                client.settimeout(1)
                self.clients.append(client)
            for client in [client for client in self.clients if client in ready]:
                try:
                    keys = client.recv(256)
                except OSError:
                    keys = b""
                if keys:
                    self.pressed(keys)
                else:
                    self.clients.remove(client)
                    client.close()
            if keyboard in ready:
                keys = os.read(keyboard, 256)
                if not keys:
                    inputs.remove(keyboard)
                if QUIT in keys:
                    return
                self.pressed(keys)
            if self.step and time.monotonic() > self.deadline:
                self.step = self.waiting = None
                say("U-Boot did not answer; the console is yours")


def attach(connection):
    """Share the console that is already open."""
    say("sharing the open console; Ctrl-T resets the board, Ctrl-] leaves")
    inputs = [connection, sys.stdin.fileno()]
    while True:
        ready, _, _ = select.select(inputs, [], [])
        if connection in ready:
            data = connection.recv(65536)
            if not data:
                say("the console was closed")
                return
            sys.stdout.buffer.write(data)
            sys.stdout.buffer.flush()
        if sys.stdin.fileno() in ready:
            keys = os.read(sys.stdin.fileno(), 256)
            if not keys:
                inputs.remove(sys.stdin.fileno())
            elif QUIT in keys:
                return
            else:
                connection.sendall(keys)


class Shell:
    """Drives the board's shell through a running console."""

    def __init__(self, connection):
        self.connection = connection
        self.output = b""

    def wait(self, pattern, timeout, poke=None):
        """Read until the pattern, sending `poke` every few seconds."""
        deadline = time.monotonic() + timeout
        poke_at = time.monotonic() + 1
        while not pattern.search(self.output):
            if PANIC.search(self.output):
                # Let the rest of the report arrive.
                timeout = min(deadline, time.monotonic() + 3)
                while time.monotonic() < timeout:
                    self.read(0.2)
                raise RuntimeError("the kernel panicked")
            now = time.monotonic()
            if now > deadline:
                raise RuntimeError("timed out")
            if poke and now > poke_at:
                self.connection.sendall(poke)
                poke_at = now + 5
            self.read(0.2)

    def log_in(self):
        """Log in as root, who has no password on the console."""
        self.output = b""
        self.connection.sendall(b"root\r")
        self.wait(PASSWORD, STEP_TIMEOUT)
        self.connection.sendall(b"\r")
        self.wait(re.compile(SHELL.pattern + rb"|" + INCORRECT.pattern), STEP_TIMEOUT)
        if INCORRECT.search(self.output):
            raise RuntimeError("the console refused root without a password")

    def read(self, timeout):
        if select.select([self.connection], [], [], timeout)[0]:
            data = self.connection.recv(65536)
            if not data:
                raise RuntimeError("the console was closed")
            self.output += data

    def text(self):
        """The output without the shell's redrawing of the line being typed."""
        lines = []
        text = re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b"", self.output).decode("utf-8", "replace")
        for line in re.split(r"[\r\n]+", text):
            # The shell redraws the line for every key; keep the last one.
            if lines and PROMPT_LINE.match(lines[-1]) and line.startswith(lines[-1]):
                lines.pop()
            if END.decode() not in line:
                lines.append(line)
        return "\n".join(lines).strip()


def run_commands(arguments):
    """Run the lines given with --run; the result is the exit status."""
    helper = None
    try:
        connection = connect()
    except OSError:
        command = [sys.executable, os.path.abspath(__file__), arguments.port]
        for name in ("image", "host", "board_ip", "controller", "tftp_port"):
            value = getattr(arguments, name)
            if value:
                command += [f"--{name.replace('_', '-')}", str(value)]
        if arguments.no_write:
            command.append("--no-write")
        helper = subprocess.Popen(
            command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL
        )
        deadline = time.monotonic() + 5
        while True:
            try:
                connection = connect()
                break
            except OSError:
                if helper.poll() is not None or time.monotonic() > deadline:
                    helper.terminate()
                    print("devboot: no console", file=sys.stderr)
                    return 1
                time.sleep(0.1)

    shell = Shell(connection)
    try:
        if arguments.reset:
            connection.sendall(RESET)
            shell.wait(LOGIN, arguments.boot_timeout)
            # What the services print would mix with the name.
            time.sleep(2)
            shell.log_in()
        for line in arguments.run:
            if not arguments.reset:
                shell.output = b""
            connection.sendall(line.encode() + b"\r")
            # A program that reads the console swallows the mark, so repeat it.
            shell.wait(ENDED, arguments.timeout, b"echo " + END + b"\r")
            print(shell.text(), flush=True)
            shell.output = b""
        return 0
    except (OSError, RuntimeError) as error:
        print(shell.text(), flush=True)
        print(f"devboot: {error}", file=sys.stderr)
        return 1
    finally:
        connection.close()
        if helper:
            helper.terminate()


def own_address():
    """This machine's address on the default route. Sends nothing."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
        probe.connect(("192.0.2.1", 9))
        return probe.getsockname()[0]


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("port", help="serial port of the SoC's console")
    parser.add_argument(
        "--image",
        default=os.path.join(ROOT, "result/.scarlet/images/scarlet-p550.img"),
        help="disk image, read again at every reset",
    )
    parser.add_argument("--host", help="this machine's address, as the board sees it")
    parser.add_argument("--board-ip", help="address for the board instead of DHCP")
    parser.add_argument(
        "--controller",
        help="serial port of the management controller (the one after the console's)",
    )
    parser.add_argument(
        "--power",
        choices=("on", "off", "status"),
        help="switch the SoC's power, or show it, and end",
    )
    parser.add_argument("--reset", action="store_true", help="reset the board first")
    parser.add_argument(
        "--no-write",
        action="store_true",
        help="leave the SD card alone and let U-Boot boot what it has",
    )
    parser.add_argument(
        "--run",
        action="append",
        metavar="LINE",
        help="run a line in the board's shell and print its output; may be repeated",
    )
    parser.add_argument(
        "--timeout", type=float, default=60, help="seconds for each --run (60)"
    )
    parser.add_argument(
        "--boot-timeout",
        type=float,
        default=240,
        help="seconds for --run to wait for the shell after --reset (240)",
    )
    parser.add_argument("--log", help="append the console output to this file")
    parser.add_argument("--tftp-port", type=int, default=69, help=argparse.SUPPRESS)
    arguments = parser.parse_args()
    arguments.host = arguments.host or own_address()
    arguments.controller = arguments.controller or controller_port(arguments.port)

    if arguments.power:
        sys.exit(set_power(arguments.controller, arguments.power))
    if arguments.run:
        sys.exit(run_commands(arguments))

    console = None
    try:
        shared = connect()
    except OSError:
        shared = None
        try:
            console = Console(arguments)
        except OSError as error:
            sys.exit(f"devboot: {error}")
    saved = termios.tcgetattr(sys.stdin) if sys.stdin.isatty() else None
    try:
        if saved:
            tty.setraw(sys.stdin)
        if shared:
            attach(shared)
        else:
            say(f"console on {arguments.port}; Ctrl-T resets the board, Ctrl-] leaves")
            console.run()
    finally:
        if saved:
            termios.tcsetattr(sys.stdin, termios.TCSADRAIN, saved)
        if console:
            os.unlink(SOCKET)
        print()


if __name__ == "__main__":
    main()
