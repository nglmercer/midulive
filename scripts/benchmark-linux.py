#!/usr/bin/env python3
"""Referencia reproducible de rendimiento Linux: composite → encode → record.

Ejecuta el selftest y resume fps/CPU, tiempos por frame y validez del MP4. No
sustituye una medición en el escritorio real del usuario; sirve para comparar
cambios en la misma máquina.
"""

import argparse
import os
import re
import statistics
import subprocess
import sys


def percentile(values, q):
    if not values:
        return 0.0
    values = sorted(values)
    index = min(len(values) - 1, max(0, round((len(values) - 1) * q / 100)))
    return values[index]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", default="target/release/midulive")
    parser.add_argument("--secs", type=int, default=8)
    parser.add_argument("--display", action="store_true", help="capturar la pantalla X11/portal en vez de fuentes sintéticas")
    parser.add_argument("--mode", choices=["1080p30", "1080p60", "720p30"], default="1080p60")
    parser.add_argument("--verbose", action="store_true", help="imprimir todos los logs del selftest")
    args = parser.parse_args()

    command = [args.binary, "--selftest", "--secs", str(args.secs)]
    if args.mode != "720p30":
        command.append(f"--{args.mode}")
    if args.display:
        command.append("--display")
    env = os.environ.copy()
    env["MIDULIVE_FRAME_TIMINGS"] = "1"
    env.setdefault("DISPLAY", ":0")
    proc = subprocess.run(command, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    output = proc.stdout
    if args.verbose or proc.returncode != 0:
        print(output, end="")

    stats = []
    stat_re = re.compile(r"t=(\d+)s fps=([0-9.]+) codificados=(\d+).*?cpu=([0-9.]+)%")
    timing_re = re.compile(
        r"programa=([0-9.]+) preview=([0-9.]+) envío_vt=([0-9.]+) otros=([0-9.]+) total=([0-9.]+) margen=(-?[0-9.]+) ms"
    )
    timings = []
    archive = None
    for line in output.splitlines():
        if match := stat_re.search(line):
            stats.append(tuple(float(x) for x in match.groups()))
        if match := timing_re.search(line):
            timings.append(tuple(float(x) for x in match.groups()))
        if line.startswith("ARCHIVO "):
            archive = line.removeprefix("ARCHIVO ").strip()

    steady = timings[len(timings) // 5 :] if timings else []
    totals = [row[4] for row in steady]
    margins = [row[5] for row in steady]
    submits = [row[2] for row in steady]
    print("\nRESUMEN")
    print(f"rc={proc.returncode} frames_medidos={len(timings)} estado_estable={len(steady)}")
    steady_stats = stats[len(stats) // 5 :] if stats else []
    if steady_stats:
        print(f"fps_medio={statistics.mean(row[1] for row in steady_stats):.2f} cpu_media={statistics.mean(row[3] for row in steady_stats):.1f}%")
    if steady:
        print(
            "total_avg={:.2f}ms total_p95={:.2f}ms submit_avg={:.2f}ms submit_p95={:.2f}ms margin_min={:.2f}ms margenes_negativos={}".format(
                statistics.mean(totals),
                percentile(totals, 95),
                statistics.mean(submits),
                percentile(submits, 95),
                min(margins),
                sum(1 for margin in margins if margin < 0),
            )
        )
    if archive and os.path.exists(archive):
        probe = subprocess.run(
            [
                "ffprobe", "-v", "error", "-select_streams", "v:0",
                "-show_entries", "stream=avg_frame_rate,nb_read_packets,duration",
                "-of", "default=noprint_wrappers=1", archive,
            ],
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        print("ffprobe_" + probe.stdout.strip().replace("\n", " "))
    return proc.returncode


if __name__ == "__main__":
    sys.exit(main())
