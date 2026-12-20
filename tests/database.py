"""Run the Rust tests that require fresh PostgreSQL databases."""
import os
import subprocess

from library import BACKEND, postgres


if __name__ == "__main__":
    with postgres() as (base, sql):
        sql("CREATE DATABASE display_links_test")
        sql("CREATE DATABASE listen_test")
        subprocess.run(
            [
                "cargo", "test", "--locked", "-p", "heya", "--", "--ignored",
                "queue_cache_formats_links_and_invalidates_by_revision",
                "synthetic_feed_refresh_keeps_identity_progress_and_subscription",
            ],
            cwd=BACKEND,
            env=dict(
                os.environ,
                HEYA_DISPLAY_LINK_TEST_DB=f"{base}/display_links_test",
                HEYA_LISTEN_TEST_DB=f"{base}/listen_test",
            ),
            check=True,
        )
