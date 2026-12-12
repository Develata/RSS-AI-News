"""Measure a single CLI, without parsing platform-specific time(1) output."""
import json
import os
import subprocess
import tempfile
import time


def measure(command, cwd, env, system, *, cpu_times=False):
    if system not in ("Darwin", "Linux"):
        raise ValueError("wait4 RSS units are only defined here for Darwin and Linux")
    # Use files so even a large receipt cannot block a child waiting on a pipe.
    # RUSAGE_CHILDREN would incorrectly carry a previous run's high-water mark.
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        start = time.perf_counter()
        with subprocess.Popen(command, cwd=cwd, env=env, stdout=stdout, stderr=stderr) as child:
            _, status, usage = os.wait4(child.pid, 0)
            seconds = time.perf_counter() - start
            child.returncode = os.waitstatus_to_exitcode(status)
            stdout.seek(0)
            if child.returncode:
                stderr.seek(0)
                raise subprocess.CalledProcessError(child.returncode, command, stdout.read(), stderr.read())
            receipt = json.load(stdout)
    peak_kib = usage.ru_maxrss // 1024 if system == "Darwin" else usage.ru_maxrss
    sample = {"elapsed_s": round(seconds, 6), "peak_rss_kib": peak_kib}
    if cpu_times:
        sample.update(user_s=round(usage.ru_utime, 6), system_s=round(usage.ru_stime, 6))
    return receipt, sample
