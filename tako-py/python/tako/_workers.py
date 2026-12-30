"""Several serving processes on one socket, and the parent that watches them."""

import contextlib
import logging
import os
import signal
import socket
import sys
import time
import traceback
from collections.abc import Callable, Iterator
from dataclasses import dataclass

WATCHED = (signal.SIGINT, signal.SIGTERM, signal.SIGCHLD)

type Serve = Callable[[Callable[[], object], int], None]

logger = logging.getLogger("tako")


@dataclass(frozen=True, slots=True)
class Worker:
    pid: int
    ready: int
    """A pipe that holds a byte once the worker serves."""
    started: float
    replacement: bool

    def was_ready(self) -> bool:
        try:
            return bool(os.read(self.ready, 1))
        except BlockingIOError:
            return False


class Supervisor:
    """Runs `serve(ready, parent)` in forks; starts no thread itself, so that it can always fork."""

    def __init__(self, serve: Serve, listener: socket.socket) -> None:
        self.serve = serve
        self.listener = listener
        self.workers: dict[int, Worker] = {}
        self.stopping = False
        self.failure: str | None = None
        self.parent, self.lifeline = os.pipe()
        """Only this process holds `lifeline`, so `parent` ends for the workers when it does."""

    def run(self, count: int) -> None:
        with _signals() as signals:
            for _ in range(count):
                self.start(replacement=False)
            while self.workers:
                received = os.read(signals, 64)
                if signal.SIGINT in received or signal.SIGTERM in received:
                    self.stop(signal.SIGKILL if self.stopping else signal.SIGTERM)
                for worker in list(self.workers.values()):
                    pid, status = os.waitpid(worker.pid, os.WNOHANG)
                    if pid:
                        self.ended(worker, os.waitstatus_to_exitcode(status))
        os.close(self.parent)
        os.close(self.lifeline)
        if self.failure:
            raise RuntimeError(self.failure)

    def start(self, *, replacement: bool) -> None:
        ready, report = os.pipe()
        os.set_blocking(ready, False)
        # What is still buffered would be written by both processes.
        sys.stdout.flush()
        sys.stderr.flush()
        # A signal before the worker has its own handlers would go to this process's pipe.
        mask = signal.pthread_sigmask(signal.SIG_BLOCK, WATCHED)
        pid = os.fork()
        if pid == 0:
            self.work(report, mask)
        signal.pthread_sigmask(signal.SIG_SETMASK, mask)
        os.close(report)
        self.workers[pid] = Worker(pid, ready, time.monotonic(), replacement)

    def work(self, report: int, mask: set[int | signal.Signals]) -> None:
        """The life of a worker; it must not get back to the code that called `App.run`."""
        code = 1
        try:
            signal.set_wakeup_fd(-1)
            signal.signal(signal.SIGCHLD, signal.SIG_DFL)
            signal.signal(signal.SIGTERM, signal.SIG_DFL)
            # Ctrl+C reaches every process of the terminal; the parent passes it on as SIGTERM.
            signal.signal(signal.SIGINT, _ignore)
            signal.pthread_sigmask(signal.SIG_SETMASK, mask)
            os.close(self.lifeline)
            self.serve(lambda: os.write(report, b"1"), self.parent)
            code = 0
        except BaseException:
            traceback.print_exc()
        finally:
            with contextlib.suppress(Exception):
                sys.stdout.flush()
                sys.stderr.flush()
            os._exit(code)

    def stop(self, number: signal.Signals) -> None:
        self.stopping = True
        self.listener.close()
        for pid in self.workers:
            os.kill(pid, number)

    def ended(self, worker: Worker, code: int) -> None:
        del self.workers[worker.pid]
        was_ready = worker.was_ready()
        os.close(worker.ready)
        if self.stopping:
            return
        how = f"signal {signal.Signals(-code).name}" if code < 0 else f"exit status {code}"
        if not was_ready and not worker.replacement:
            self.failure = f"worker {worker.pid} did not start: {how}"
            self.stop(signal.SIGTERM)
            return
        logger.error("worker %d ended with %s, starting another", worker.pid, how)
        # One that dies at once must not keep this process busy forking.
        time.sleep(max(0.0, worker.started + 1 - time.monotonic()))
        self.start(replacement=True)


def _ignore(*_: object) -> None:
    pass


@contextlib.contextmanager
def _signals() -> Iterator[int]:
    """A pipe that gets the number of each watched signal, whichever thread the signal hits."""
    received, wakeup = os.pipe()
    os.set_blocking(wakeup, False)
    before = signal.set_wakeup_fd(wakeup)
    handlers = [(number, signal.signal(number, _ignore)) for number in WATCHED]
    try:
        yield received
    finally:
        for number, handler in handlers:
            signal.signal(number, handler)
        signal.set_wakeup_fd(before)
        os.close(received)
        os.close(wakeup)
