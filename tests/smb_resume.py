"""Run SMB bootstrap checkpoint recovery against synthetic files and disposable PostgreSQL."""
import os
import subprocess

from library import BACKEND, postgres


if __name__ == "__main__":
    with postgres() as (base, sql):
        sql("CREATE DATABASE smb_resume_test")
        subprocess.run(
            [
                "cargo", "test", "--offline", "--locked", "-p", "heya", "--", "--ignored",
                "smb_bootstrap_reconciles_churn_and_resumes_interrupted_checkpoints",
            ],
            cwd=BACKEND,
            env=dict(os.environ, HEYA_SMB_BOOTSTRAP_TEST_DB=f"{base}/smb_resume_test"),
            check=True,
        )
