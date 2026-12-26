"""先 cargo test --test sync_bench --no-run，传入测试程序路径与场景名。输出 JSON。"""
import json, os, subprocess, sys, tempfile, time
from pathlib import Path
sys.stdout.reconfigure(encoding="utf-8")
from collections import defaultdict
import psutil

def run(exe, scenario):
    with tempfile.TemporaryDirectory() as root:
        return sample(exe, scenario, root)

def sample(exe, scenario, root):
    # 内存为进程峰值，I/O 为本进程计数，均含同进程的回环对端。
    env = dict(os.environ, RUSTSYNC_MEASURE="1", RS_SCENARIO=scenario,
               RUSTSYNC_STATE_DIR=str(Path(root) / "state"), TEMP=root, TMP=root, TMPDIR=root)
    proc = subprocess.Popen([exe, "--ignored", "--nocapture"], env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    monitor = psutil.Process(proc.pid)
    stages = defaultdict(list)
    reading = False
    peak = 0
    end = None
    cache = None
    cache_peak = next_poll = 0
    # 由父进程观测提交事件，排除首块前的启动和末块后的收尾。
    publishes = []
    for line in proc.stdout:
        observed = time.monotonic_ns()
        line = line.decode("utf-8", errors="replace").strip()
        print(line, flush=True)
        # 单线程 libtest 会把用例名和首条输出写在同一行。
        if line.split()[-1:] == ["RS_BEGIN"]:
            reading = True
            cache = next(Path(root).glob("*/dst/.RustSync")) / "cache"
            before = monitor.io_counters()
        if reading and line.startswith("RS_PHASE "):
            # 只扫描本次实验的目标端临时组装目录。事件之间可能漏掉瞬时峰值。
            if time.monotonic() >= next_poll:
                next_poll = time.monotonic() + .01
                try:
                    cache_peak = max(cache_peak, sum(p.stat().st_size for p in cache.iterdir() if p.is_file()))
                except (FileNotFoundError, PermissionError):
                    pass
            _, stage, us, size = line.split()
            if stage == "publish":
                publishes.append(observed)
            stages[stage].append((int(us), int(size)))
        if line.startswith("RS_BYTES "):
            _, owner, peer, physical, logical = line.split()
        if line.startswith("RS_END "):
            reading = False
            end = line.split()
            try:
                peak = monitor.memory_info().peak_wset if os.name=="nt" else monitor.memory_info().rss
                after = monitor.io_counters()
            except psutil.NoSuchProcess:
                after = before
    assert proc.wait() == 0 and end, "基准失败或未实际执行"
    _, us, count, size = end
    result = dict(scenario=scenario, us=int(us), files=int(count), bytes=int(size),
                  mib_s=round(int(size)*1e6/int(us)/(1<<20),3), connections=len(stages["established"]), attempts=len(stages["connect"]), owner=int(owner), peer=int(peer), physical=int(physical), logical=int(logical),
                  read_bytes=after.read_bytes-before.read_bytes, write_bytes=after.write_bytes-before.write_bytes,
                  cache_peak_sample_bytes=cache_peak, peak_wset=peak if os.name=="nt" else None, rss=peak if os.name!="nt" else None)
    gaps = [(b - a) // 1000 for a, b in zip(publishes, publishes[1:])]
    result["publish_gap_us"] = dict(max=max(gaps, default=None),
                                    near_8s=sum(7_000_000 <= g <= 9_000_000 for g in gaps))
    for name, samples in stages.items():
        times = sorted(t for t,_ in samples)
        result[name] = dict(n=len(times), us=sum(times), bytes=sum(s for _,s in samples),
                            p50=times[len(times)//2], p95=times[len(times)*95//100], max=times[-1])
    print(json.dumps(result),flush=True)

if __name__ == "__main__":
    for scenario in sys.argv[2:] or ["single","dual","slow","small","large","edit","resume"]:
        run(sys.argv[1],scenario)
