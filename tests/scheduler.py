"""Exercise the actual Heya roles against a disposable PostgreSQL database."""
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "metadata/tests"))
from acceptance import Service, eventually, framework, http, postgres


def check_scheduler(server, sql):
    def cron(*args, **kwargs):
        return server.cli("cron", *args, **kwargs)

    def cleanup():
        return json.loads(cron("list"))[0]

    def history():
        return json.loads(cron("history"))

    def overdue():
        sql("UPDATE task_schedule SET next_run = now() - interval '10 days' WHERE name='cleanup'")

    cron("set", "cleanup", "0 0 0 * * *", success=False)
    cron("set", "cleanup", "77 * * * *", success=False)
    cron("run", "missing", success=False)
    assert cleanup()["expression"] == "17 * * * *"
    # Independent cron processes must dispatch one job across all missed slots.
    overdue()
    with ThreadPoolExecutor(max_workers=4) as threads:
        list(threads.map(lambda _: cron("once"), range(4)))
    assert len(history()) == 1
    assert sql("SELECT next_run > now() FROM task_schedule WHERE name='cleanup'") == "t"
    cron("run", "cleanup", success=False)
    overdue()
    cron("once")
    assert len(history()) == 1
    assert sql("SELECT next_run > now() FROM task_schedule WHERE name='cleanup'") == "t"

    # A missing River job must not prevent the next delivery.
    sql("DELETE FROM river_job WHERE kind = 'maintenance'")
    overdue()
    with server.run("cron"):
        eventually(lambda: len(history()) == 2)
    assert [r["state"] for r in history()] == ["available", "interrupted"]
    sql("UPDATE task_run SET finished_at = now() - interval '31 days' WHERE outcome = 'interrupted'")
    with server.run("worker"):
        eventually(lambda: cleanup()["state"] == "completed")
        assert cleanup()["affected"] == 1 and len(history()) == 1
        cron("pause", "cleanup")
        cron("once")
        assert len(history()) == 1
        cron("run", "cleanup")
        eventually(lambda: cleanup()["state"] == "completed")
        assert cleanup()["next_run"] is None and len(history()) == 2
    cron("resume", "cleanup")
    assert cleanup()["next_run"] is not None
    cron("set", "cleanup", "0 0 * * *")
    assert cleanup()["next_run"].endswith("T00:00:00Z")
    print("backend · concurrent dispatch, recovery, separate roles, cleanup and schedule edits passed")

    server.env["HEYA_CRON"] = "true"
    overdue()
    with server.run("worker"):
        eventually(lambda: len(history()) == 3 and cleanup()["state"] == "completed")
    server.env["HEYA_WORKER"] = "true"
    overdue()
    with server.run("serve") as url:
        eventually(lambda: len(history()) == 4 and cleanup()["state"] == "completed")
        stats = json.loads(http(url + "/stats")[0])
        assert stats["schedules"] == json.loads(cron("list"))
        server.cli("queue-ping")
        eventually(lambda: sql("SELECT count(*) FROM river_job WHERE kind='probe' AND state='completed'") == "2")
        http(url + "/health/ready")
    print("backend · worker with cron and combined HTTP, worker and cron passed")


if __name__ == "__main__":
    with postgres() as (base, execute):
        execute("CREATE DATABASE backend")
        service = Service("heya", base + "/backend")
        framework(service, execute, "backend")
        check_scheduler(service, lambda query: execute(query, "backend"))
