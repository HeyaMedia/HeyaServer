"""Exercise the administrator contract with the real server, worker and River queue."""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import json
import os
import secrets
import shutil
import subprocess as sp
import tempfile
from uuid import uuid4
from urllib import request
from datetime import datetime

from client import API, DATA
from acceptance import Service, eventually, postgres

PREFIX = "/v1/admin/"


def check_admin(server, sql, root):
    password = secrets.token_urlsafe(24)
    sp.run([server.binary,"user","add","owner","--admin","--password-stdin"],
           input=password+"\n", text=True, env=server.env, check=True)
    server.cli("user","disable","owner",success=False)
    admin_credentials = dict(username="owner",password=password)
    viewer_credentials = dict(username="viewer",password=secrets.token_urlsafe(24))
    with server.run("serve") as url:
        guest, owner, viewer = API(url), API(url), API(url)
        def admin(path, *args, **kwargs):
            return owner.fetch(PREFIX+path,*args,**kwargs)
        for username in ("owner","nobody"):
            assert guest.fetch("/v1/sessions","POST",dict(username=username,password="wrong"),401)["code"]=="invalid_credentials"
        guest.fetch("/v1/sessions","POST",{**admin_credentials,"client_name":"bad\nname"},400)
        owner.login({**admin_credentials,"client_name":"Bedroom TV"})
        profile = owner.fetch("/v1/sessions/current")
        assert profile["admin"] and profile["username"]=="owner"
        admin("users/"+profile["id"], "PATCH", {"admin":False}, 409)
        who = admin("users", "POST", viewer_credentials, 201)["id"]
        admin("users","POST",viewer_credentials,409)
        viewer.login(viewer_credentials)
        assert not viewer.fetch("/v1/sessions/current")["admin"]
        spec = json.loads(server.cli("openapi"))
        assert not any(n[-1].isdigit() for n in spec["components"]["schemas"])
        paths = {k:v for k,v in spec["paths"].items() if k.startswith(PREFIX)}
        for path, methods in paths.items():
            for method, op in methods.items():
                assert op["security"] == [{"session":[]}], (path,method)
                assert {"401","403"} <= op["responses"].keys()
                target = path.replace("{id}",str(uuid4())).replace("{name}","library")
                guest.fetch(target,method.upper(),code=401)
                viewer.fetch(target,method.upper(),code=403)
        assert owner.fetch("/v1/libraries")==[]
        dashboard = admin("overview")
        assert dashboard["counts"]["sessions"]==2
        assert dashboard["database"]["size_bytes"]>0
        assert not any(p["worker"] for p in dashboard["processes"])
        assert {q["name"] for q in admin("queues")}=={"default","maintenance","library","library_processing","sonic","markers"}
        assert len(admin("roots"))==1
        assert next(row for row in admin("sessions") if row["current"])["client_name"]=="Bedroom TV"
        assert admin("users/"+profile["id"],"DELETE",code=409)["code"]=="cannot_remove_own_admin_access"
        assert dashboard["observed_at"].endswith("Z") and datetime.fromisoformat(dashboard["observed_at"].replace("Z","+00:00")).tzinfo
        for op in (paths[PREFIX+"users"]["post"],paths[PREFIX+"users/{id}"]["patch"]):
            assert op["responses"]["429"]["x-error-codes"] == ["busy"]
        schemas=spec["components"]["schemas"]
        assert "running" in schemas["Job"]["properties"]["state"]["enum"]
        assert "root_offline" in schemas["Attempt"]["properties"]["error_code"]["enum"]
        assert "ScanReport" in schemas and "SyncReport" in schemas and "ProviderTiming" in schemas
        assert schemas["SignIn"]["properties"]["created_at"]["format"]=="date-time"
        assert "last_error_code" in schemas["AdminLibrary"]["properties"]
        assert not any("digest" in s or "token" in s for s in admin("sessions"))
        print("Admin · protected routes, current role, bootstrap and separated library access passed")

        folder = root/"Films"
        folder.mkdir()
        (folder/"Feature (2024).mp4").write_bytes(b"fixture\n")
        outside = root.parent/"outside"
        outside.mkdir()
        (root/"escape").symlink_to(outside, target_is_directory=True)
        create = dict(name="films",kind="movies",root_path=str(folder))
        for bad in [outside, root/"escape", root/".."/"outside"]:
            admin("libraries","POST",{**create,"root_path":str(bad)},403)
        # An empty directory underneath an offline mount is not a local library.
        for path in (str(root/"offline-mount"), "smb://media.invalid/storage", "smb://other.invalid/storage"):
            admin("libraries","POST",{**create,"root_path":path},403)
        lib = admin("libraries","POST",create,201)["id"]
        admin("libraries","POST",create,409)
        lib_path="libraries/"+lib
        admin(lib_path,"PATCH",{"enrich":True,"scheduled":True},204)
        assert admin("libraries")[0]["scheduled"] is True
        admin("users/"+who,"PATCH",{"library_ids":[lib]},204)
        assert viewer.fetch("/v1/libraries")[0]["id"]==lib
        assert not owner.fetch("/v1/libraries")
        admin("users/"+who,"PATCH",{"library_ids":[str(uuid4())]},400)
        assert viewer.fetch("/v1/libraries")[0]["id"]==lib

        def state(jid):
            return admin("jobs/"+str(jid))["state"]
        def scan():
            return admin(lib_path+"/scans","POST",{},202)["job_id"]
        assert admin(lib_path+"/sonic","POST",{},400)["code"]=="music_library_required"
        admin("libraries/"+str(uuid4())+"/sonic","POST",{},404)
        admin("jobs/999999999",code=404)
        job = scan()
        assert scan()==job and state(job)=="available"
        admin("jobs/"+str(job),"POST",{"action":"cancel"})
        assert state(job)=="cancelled"
        admin("jobs/"+str(job),"POST",{"action":"retry"})
        assert state(job)=="available"
        with server.run("worker"):
            eventually(lambda:state(job)=="completed")
            assert any(p["worker"] and p["online"] for p in admin("overview")["processes"])
            admin("jobs/"+str(job),"POST",{"action":"retry"},409)
            assert admin("scans?job_id="+str(job))[0]["processed"]==1
            assert admin("scans?job_id="+str(job))[0]["progress_unit"]=="files"
            eventually(lambda:admin("libraries")[0]["items"]==1)
            assert admin("libraries")[0]["processing_pending"]==0
            assert admin(lib_path+"/issues")[0]["probe_error"]=="invalid_media"
            assert admin("libraries")[0]["indexed_bytes"]==8
            admin("queues/library","PUT",{"paused":True},204)
            assert next(q for q in admin("queues") if q["name"]=="library")["paused"]
            admin("queues/*","PUT",{"paused":True},404)
        print("Admin · scope checks, atomic grants, queue pause, cancellation, retry and scan history passed")

        moved=root/"offline"
        folder.rename(moved)
        failed=scan()
        with server.run("worker"):
            eventually(lambda:any(p["worker"] for p in admin("overview")["processes"]))
            assert state(failed)=="available"
            admin("queues/library","PUT",{"paused":False},204)
            eventually(lambda:state(failed)=="discarded")
            failure=admin("scans?job_id="+str(failed))[0]
            assert failure["stage"]=="failed" and failure["error_code"]=="root_offline", failure
            assert admin("libraries")[0]["last_report"]["files"]==1
            summary=admin("libraries")[0]
            assert summary["last_attempt_id"]==failure["id"] and summary["last_stage"]=="failed"
            assert summary["last_error_code"]=="root_offline"
            assert admin("overview")["counts"]["failed_scans_24h"]==1
            moved.rename(folder)
            admin("jobs/"+str(failed),"POST",{"action":"retry"})
            eventually(lambda:state(failed)=="completed")
            assert [r["stage"] for r in admin("scans?job_id="+str(failed))]==["completed","failed"]
        assert not admin("scans?active=true")
        admin("schedules/library_scan","PUT",{"enabled":True,"expression":"65 * * * *"},400)
        admin("schedules/library_scan","PUT",{"enabled":True,"expression":"0 1 * * *"},204)
        assert next(s for s in admin("schedules") if s["name"]=="library_scan")["next_run"].endswith("T01:00:00Z")
        admin("schedules/library_scan","PUT",{"enabled":False},204)
        admin("schedules/library_scan","PUT",{},400)
        admin("schedules/library_scan","PUT",{"expression":"15 2 * * *"},204)
        paused=next(s for s in admin("schedules") if s["name"]=="library_scan")
        assert paused["expression"]=="15 2 * * *" and not paused["enabled"] and paused["next_run"] is None
        run=admin("schedules/library_scan/runs","POST",code=202)
        assert run["state"]==state(run["job_id"])=="available"
        admin("schedules/library_scan/runs","POST",code=409)
        assert admin("runs")[0]["job_id"]==run["job_id"]
        with server.run("worker"):
            eventually(lambda:state(run["job_id"])=="completed")
            eventually(lambda:admin("scans")[0]["job_id"]!=failed and admin("scans")[0]["stage"]=="completed")
        print("Admin · offline root, failed scan, last good inventory, retry and scheduled dispatch passed")

        # Hold the scan-run table before the worker records its attempt.
        # The worker already owns the inventory lock at that point.
        locking=scan()
        with ThreadPoolExecutor(max_workers=1) as blocker:
            lock=blocker.submit(sql,"BEGIN; LOCK TABLE scan_run IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(8); ROLLBACK")
            eventually(lambda:sql("SELECT count(*) FROM pg_locks WHERE relation='scan_run'::regclass AND mode='AccessExclusiveLock' AND granted")=="1")
            with server.run("worker"):
                eventually(lambda:sql("SELECT count(*) FROM pg_locks WHERE relation='scan_run'::regclass AND NOT granted")!="0")
                assert admin(lib_path,"DELETE",code=409)["code"]=="scan_active"
                assert admin(lib_path,"PATCH",{"root_path":str(root)},409)["code"]=="scan_active"
                lock.result(timeout=12)
                eventually(lambda:state(locking)=="completed")

        # Cancel processing while the committed inventory remains available.
        tools=root.parent/"tools"
        tools.mkdir()
        tool=tools/"ffprobe"
        tool.write_text('#!/bin/sh\ntouch "$MARKER"\nexec sleep 12\n')
        tool.chmod(0o755)
        marker=tools/"started"
        old_path=server.env["PATH"]
        server.env.update(PATH=str(tools)+os.pathsep+old_path, MARKER=str(marker))
        new=folder/"Second (2025).mp4"
        shutil.copyfile(DATA/"media/video/res/test-480p.mp4",new)
        pending=scan()
        with server.run("worker"):
            eventually(marker.is_file)
            eventually(lambda:state(pending)=="completed")
            current=admin("scans?job_id="+str(pending))[0]
            assert current["stage"]=="completed" and current["total"]==2
            assert admin("overview")["counts"]["running_scans"]==0
            assert admin("libraries")[0]["processing_pending"]==1
            running=admin("jobs?queue=library_processing&state=running")[0]
            assert running["library_id"]==lib and running["kind"]=="library_process"
            admin("queues/library_processing","PUT",{"paused":True},204)
            admin("jobs/"+str(running["id"]),"POST",{"action":"cancel"})
            eventually(lambda:state(running["id"])=="cancelled")
        assert admin("libraries")[0]["last_report"]["files"]==2
        assert admin("libraries")[0]["processing_pending"]==1
        server.env["PATH"]=old_path
        admin("queues/library_processing","PUT",{"paused":False},204)
        with server.run("worker"):
            hits=eventually(lambda:viewer.fetch("/v1/items?q=Second"))
        hit=hits[0]
        source=viewer.fetch("/v1/items/"+hit["id"])["sources"][0]["id"]
        media="/v1/files/"+source+"/content"
        viewer.fetch(media, "HEAD")
        viewer.fetch(media,Range="bytes=0-63",code=206)
        metrics=admin("overview")["traffic"]
        assert metrics["transfers"]==1 and metrics["media_bytes_read"]==64
        assert metrics["client_errors"]>0 and metrics["server_errors"]==0
        print("Admin · inventory protection, processing cancellation and recovery, and stream counters passed")

        lookup=admin("metadata?state=queued")[0]
        item=lookup["id"]
        target="metadata/"+item
        admin(target+"/retry","POST",code=409)
        sql(f"UPDATE metadata_item SET state='failed',error_code='request_expired' WHERE local_id='{item}'")
        admin(target+"/retry","POST",code=202)
        candidate=str(uuid4())
        outcome=json.dumps(dict(request_id=str(uuid4()),state="needs_selection",
            candidates=[dict(id=None,kind="movie",title="Film",date=None,candidate=candidate)]))
        sql(f"UPDATE metadata_item SET state='needs_selection',outcome='{outcome}' WHERE local_id='{item}'")
        assert admin("metadata?state=needs_selection")[0]["candidates"][0]["candidate"]==candidate
        admin(target+"/select","POST",{"choice":str(uuid4())},409)
        admin(target+"/select","POST",{"choice":candidate},202)
        assert sql(f"SELECT payload->>'candidate' FROM metadata_item WHERE local_id='{item}'")==candidate
        assert admin("overview")["metadata"]["lookup_counts"]["queued"]>=1
        assert admin(target)["id"]==item
        assert admin(target+"/refresh","POST",code=409)["code"]=="match_required"
        bound=str(uuid4())
        sql(f"UPDATE metadata_item SET state='ready',entity_id='{bound}',language='en-US' WHERE local_id='{item}'")
        sql(f"INSERT INTO metadata_snapshot(entity_id,language,wanted) VALUES('{bound}','en-US',false)")
        assert admin(target+"/refresh","POST",code=202)=={"queued":1}
        assert admin(lib_path+"/metadata/refresh","POST",code=202)=={"queued":0}
        assert admin(target)["refresh_pending"]
        sql("UPDATE metadata_snapshot SET wanted=false")
        assert admin(lib_path+"/metadata/refresh","POST",code=202)=={"queued":1}
        admin(lib_path,"PATCH",{"enrich":False},204)
        assert admin(target+"/refresh","POST",code=409)["code"]=="enrichment_disabled"
        assert admin(lib_path+"/metadata/refresh","POST",code=409)["code"]=="enrichment_disabled"
        admin(lib_path,"PATCH",{"enrich":True,"refresh_metadata":True},204)
        assert admin("libraries")[0]["refresh_metadata"]

        session=next(s for s in admin("sessions") if s["user_id"]==who)
        admin("sessions/"+session["id"],"DELETE",code=204)
        viewer.fetch("/v1/libraries",code=401)
        viewer.login(viewer_credentials)
        admin("users/"+who,"PATCH",{"admin":True},204)
        viewer.fetch("/v1/sessions/current",code=401)
        viewer.login(viewer_credentials)
        viewer.fetch(PREFIX+"overview")
        admin("users/"+who,"PATCH",{"admin":False,"enabled":False},204)
        viewer.fetch(PREFIX+"overview",code=401)
        new_password=secrets.token_urlsafe(24)
        admin("users/"+who,"PATCH",{"password":new_password,"enabled":True,"library_ids":[]},204)
        viewer.fetch("/v1/sessions","POST",viewer_credentials,401)
        viewer.login(dict(username="viewer",password=new_password))
        assert not viewer.fetch("/v1/libraries")
        events=admin("activity")
        assert {"metadata.selected","user.created","scan.failed","queue.resumed","task.completed"} <= {e["action"] for e in events}
        assert admin("activity?limit=1&before="+str(events[0]["id"]))==events[1:2]
        data=json.dumps([admin(p) for p in ("users","sessions","overview","activity","jobs","scans")])
        for private in [password,new_password,viewer_credentials["password"],"argon2","password_hash","digest",str(folder),owner.auth["Authorization"][7:]]:
            assert private not in data
        samples = eventually(lambda: admin("resources"))
        assert samples[0]["resident_bytes"] > 0 and samples[0]["total_bytes"] > 0, samples
        assert 0 <= samples[0]["available_bytes"] <= samples[0]["total_bytes"], samples
        for report in (admin("diagnostics"),json.loads(server.cli("doctor"))):
            assert report["services"]["http_processes"] == 1
            assert report["services"]["scan_errors_24h"] > 0
            assert report["ffmpeg"] and report["ffprobe"] and "software" in report["video_candidates"]
            safe = json.dumps(report)
            for private in [who,lib,"viewer","owner",str(root),"Feature",candidate,password,owner.auth["Authorization"][7:]]:
                assert private not in safe
        print("Admin · process resource samples and redacted API and CLI diagnostics passed")
        print("Admin · lookup selection, session revocation, role changes, password rotation and redacted activity passed")

        for route in ["activity","scans","jobs?queue=library","runs","metadata",lib_path+"/issues"]:
            sep = "&" if "?" in route else "?"
            expected=admin(route+sep+"limit=200")
            for n in (0,1,1000):
                req=request.Request(url+PREFIX+route+sep+"limit=1&include_total=true&offset="+str(n),headers=owner.auth)
                with request.urlopen(req,timeout=10) as r:
                    assert int(r.headers["X-Total-Count"])==len(expected),route
                    assert json.load(r)==expected[n:n+1],route
        admin("jobs?before=3&offset=1",code=400)
        admin("scans?limit=abc",code=400)
        print("Admin · exact job reads, UTC timestamps, optional totals, offsets and pause-preserving edits passed")

        admin("users/"+who,"PATCH",{"library_ids":[lib]},204)
        ticket=viewer.fetch("/v1/files/"+source+"/ticket","POST")["url"]
        viewer.fetch("/v1/items/"+hit["id"]+"/progress","PUT",{"position":500,"unit":"ms"},204)
        admin(lib_path,"PATCH",{"root_path":str(outside)},403)
        admin(lib_path,"PATCH",{"root_path":str(root/"escape")},403)
        folder.rename(moved)
        admin(lib_path,"PATCH",{"root_path":str(moved)},204)
        guest.fetch(ticket,code=404)
        viewer.fetch("/v1/items/"+hit["id"],code=404)
        assert not admin("libraries")[0]["indexed"]
        with server.run("worker"):
            eventually(lambda:admin("libraries")[0]["indexed"])
        assert viewer.fetch("/v1/items/"+hit["id"])["item"]["position"]==500
        assert new.name in [p.name for p in moved.iterdir()]
        admin(lib_path,"DELETE",code=204)
        assert not admin("libraries") and not viewer.fetch("/v1/libraries")
        assert (moved/new.name).is_file()
        assert sql("SELECT count(*) FROM metadata_item")=="0"
        assert sql("SELECT count(*) FROM media_progress")=="0"
        admin("users/"+who,"DELETE",code=204)
        viewer.fetch("/v1/sessions/current",code=401)
        guest.fetch("/v1/sessions","POST",dict(username="viewer",password=new_password),401)
        names={e["action"]:e["subject_name"] for e in admin("activity")}
        assert names["library.deleted"]=="films" and names["user.deleted"]=="viewer"
        admin("users/"+who,"DELETE",code=404)
        admin(lib_path,"DELETE",code=404)
        print("Admin · active scan protection, root changes, progress, index-only removal and account deletion passed")


if __name__=="__main__":
    with postgres() as (base, execute), tempfile.TemporaryDirectory() as tmp:
        root=Path(tmp).resolve()/"approved"
        root.mkdir()
        (root/"offline-mount").mkdir()
        server=Service("heya",base+"/postgres",HEYA_LIBRARY_ROOTS=str(root),
                       HEYA_SMB_SHARE="smb://media.invalid/storage",HEYA_SMB_MOUNT=str(root/"offline-mount"))
        server.cli("migrate")
        check_admin(server,execute,root)
