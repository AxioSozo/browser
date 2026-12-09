head 6d21999cd6e6 vs base (dev) 452e51fb22ba: OK 14, PRE_EXISTING 2, REGRESSION 8

| gate | head | base (dev) | verdict |
| --- | --- | --- | --- |
| python:test_lifecycle.py | NOT_RUN | PASS | REGRESSION |
| python:test_linux_desktop.py | NOT_RUN | PASS | REGRESSION |
| python:test_manifest_accept_install.py | NOT_RUN | PASS | REGRESSION |
| python:test_session_cleanup.py | NOT_RUN | PASS | REGRESSION |
| python:test_storage.py | NOT_RUN | PASS | REGRESSION |
| python:test_terminal_handoff_cleanup.py | NOT_RUN | PASS | REGRESSION |
| python:test_terminal_handoff_leaf.py | NOT_RUN | PASS | REGRESSION |
| python:test_zen_profile.py | NOT_RUN | PASS | REGRESSION |
| python:test_release_preview.py | NOT_RUN | FAIL | PRE_EXISTING |
| python:test_understand_fixture_install.py | NOT_RUN | FAIL | PRE_EXISTING |
| cargo-build | PASS | PASS | OK |
| cargo-clippy | PASS | PASS | OK |
| cargo-fmt | PASS | PASS | OK |
| cargo-test | PASS | PASS | OK |
| dev-doctor | EXPECTED_NONZERO | EXPECTED_NONZERO | OK |
| python-compile | PASS | PASS | OK |
| python:test_agent_notify_install.py | PASS | PASS | OK |
| python:test_dev.py | PASS | PASS | OK |
| python:test_dev_cleanup.py | PASS | PASS | OK |
| python:test_fixtures.py | PASS | PASS | OK |
| python:test_gui_engine_chromium.py | PASS | PASS | OK |
| python:test_gui_view_pixels.py | PASS | PASS | OK |
| python:test_key_fixture.py | PASS | PASS | OK |
| python:test_key_fixture_lock.py | PASS | PASS | OK |
