#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Verify DaVinci Resolve Color-page OFX render safety and deferred sync contracts.

Requires Windows, GYROFLOW_RESOLVE_TEST_CORE pointing to gyroflow_ofx.dll, and
GYROFLOW_RESOLVE_TEST_PROJECT pointing to a valid read-only .gyroflow project.
"""
import ctypes
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import build_jianying_package as build

RENDER = b"OfxImageEffectActionRender"
SYNC = b"OfxActionSyncPrivateData"
USER = b"OfxChangeUserEdited"
PLUGIN = b"OfxChangePluginEdited"


def _load_fixture(fixture_path, core_copy, trace_path, strict, project_path):
    lib = ctypes.CDLL(str(fixture_path))
    declarations = {
        "fixture_set_host_name": ([ctypes.c_char_p], None),
        "fixture_open": ([ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_int, ctypes.c_int], ctypes.c_int),
        "fixture_new_instance": ([], ctypes.c_void_p),
        "fixture_create": ([ctypes.c_void_p], ctypes.c_int),
        "fixture_import_value": ([ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int, ctypes.c_double, ctypes.c_char_p], ctypes.c_int),
        "fixture_notify": ([ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_double], ctypes.c_int),
        "fixture_action": ([ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_double], ctypes.c_int),
        "fixture_snapshot": ([ctypes.c_void_p], ctypes.c_char_p),
        "fixture_output_data": ([ctypes.c_void_p, ctypes.POINTER(ctypes.c_size_t)], ctypes.c_void_p),
        "fixture_error": ([], ctypes.c_char_p),
        "fixture_close": ([], None),
        "fixture_reset_after_unload": ([], None),
        "fixture_resolve_color_source": ([ctypes.c_void_p, ctypes.c_char_p, ctypes.c_double], None),
        "fixture_needs_syncing": ([ctypes.c_void_p], ctypes.c_int),
        "fixture_param_num_keys": ([ctypes.c_void_p, ctypes.c_char_p], ctypes.c_int),
    }
    for name, (args, res) in declarations.items():
        fn = getattr(lib, name)
        fn.argtypes, fn.restype = args, res

    lib.fixture_set_host_name(b"DaVinciResolve")
    status = lib.fixture_open(str(core_copy), str(trace_path), int(strict), 1)
    if status != 0:
        raise RuntimeError(lib.fixture_error().decode("utf-8", errors="replace"))
    data = json.loads(project_path.read_text(encoding="utf-8"))
    fps = float(data["video_info"]["fps"])
    source_path = project_path.with_suffix(".mp4")
    return lib, source_path, fps


def _snapshot(lib, inst):
    return json.loads(lib.fixture_snapshot(inst).decode("utf-8"))


def _output_bytes(lib, inst):
    count = ctypes.c_size_t()
    ptr = lib.fixture_output_data(inst, ctypes.byref(count))
    return ctypes.string_at(ptr, count.value)


def _render_writes(trace_path):
    writes = []
    for line in trace_path.read_text(encoding="utf-8").splitlines():
        evt = json.loads(line)
        if evt.get("action") == "OfxImageEffectActionRender" and evt.get("event") in ("parameter_write", "property_write"):
            writes.append(evt)
    return writes


def _run_case_worker(spec_path):
    spec = json.loads(Path(spec_path).read_text(encoding="utf-8"))
    mode = spec["mode"]
    core_copy = Path(spec["core_copy"])
    fixture_path = Path(spec["fixture_path"])
    project_src = Path(spec["project_src"])
    result_path = Path(spec["result_path"])

    with tempfile.TemporaryDirectory(prefix="resolve-session-") as session_dir:
        session_path = Path(session_dir)
        trace_path = session_path / "trace.jsonl"
        for key in ("NO_OPENCL", "NO_WGPU"):
            os.environ.pop(key, None)
        os.environ["GYROFLOW_DATA_DIR"] = str(session_path / "data")

        if mode == "keyframed_project":
            kf_project = session_path / "keyframed.gyroflow"
            data = json.loads(project_src.read_text(encoding="utf-8"))
            data["keyframes"] = {
                "Fov": {
                    "0": {"value": 0.9, "easing": "NoEasing"},
                    "1000000": {"value": 1.1, "easing": "NoEasing"},
                }
            }
            kf_project.write_text(json.dumps(data), encoding="utf-8")
            project_for_host = kf_project
        else:
            project_for_host = project_src

        lib, source_path, fps = _load_fixture(
            fixture_path,
            core_copy,
            trace_path,
            bool(spec.get("strict", True)),
            project_for_host,
        )
        try:
            inst = lib.fixture_new_instance()
            lib.fixture_resolve_color_source(inst, str(source_path).encode("utf-8"), fps)

            if mode == "optional_actions":
                create_status = lib.fixture_create(inst)
                actions = [
                    "OfxActionBeginInstanceEdit",
                    "OfxActionEndInstanceEdit",
                    "OfxImageEffectActionGetFramesNeeded",
                    "OfxImageEffectActionGetClipPreferences",
                    "OfxCustomHostAction",
                ]
                statuses = {
                    name: lib.fixture_action(inst, name.encode("utf-8"), USER, 6.0)
                    for name in actions
                }
                report = {"create_status": create_status, "statuses": statuses}
            elif mode == "render_case":
                import_status = 0
                if spec.get("prebound", False):
                    import_status = lib.fixture_import_value(
                        inst, b"ProjectPath", 2, 0.0, str(project_for_host).encode("utf-8")
                    )
                create_status = lib.fixture_create(inst)
                after_create = _snapshot(lib, inst)
                render_status = lib.fixture_action(inst, RENDER, USER, 6.0)
                render_writes = _render_writes(trace_path)
                after_render = _snapshot(lib, inst)
                needs_syncing = lib.fixture_needs_syncing(inst)
                out = _output_bytes(lib, inst)
                report = {
                    "import_status": import_status,
                    "create_status": create_status,
                    "after_create": after_create,
                    "render_status": render_status,
                    "render_writes": render_writes,
                    "after_render": after_render,
                    "needs_syncing": needs_syncing,
                    "out_len": len(out),
                    "out_nonzero": any(out),
                    "out_sha256": hashlib.sha256(out).hexdigest(),
                }
                if spec.get("do_sync", False):
                    report["sync_status"] = lib.fixture_action(inst, SYNC, PLUGIN, 6.0)
                    report["synced"] = _snapshot(lib, inst)
            elif mode == "user_edit_before_sync":
                create_status = lib.fixture_create(inst)
                render_status = lib.fixture_action(inst, RENDER, USER, 6.0)
                render_writes = _render_writes(trace_path)
                needs_syncing = lib.fixture_needs_syncing(inst)
                import_status = lib.fixture_import_value(inst, b"Smoothness", 1, 48.0, None)
                notify_status = lib.fixture_notify(inst, b"Smoothness", USER, 6.0)
                after = _snapshot(lib, inst)
                report = {
                    "create_status": create_status,
                    "render_status": render_status,
                    "render_writes": render_writes,
                    "needs_syncing": needs_syncing,
                    "import_status": import_status,
                    "notify_status": notify_status,
                    "after": after,
                }
            elif mode == "keyframed_project":
                create_status = lib.fixture_create(inst)
                render_status = lib.fixture_action(inst, RENDER, USER, 6.0)
                render_writes = _render_writes(trace_path)
                after_render = _snapshot(lib, inst)
                needs_syncing = lib.fixture_needs_syncing(inst)
                out = _output_bytes(lib, inst)
                sync_status = lib.fixture_action(inst, SYNC, PLUGIN, 6.0)
                fov_num_keys = lib.fixture_param_num_keys(inst, b"Fov")
                synced = _snapshot(lib, inst)
                report = {
                    "create_status": create_status,
                    "render_status": render_status,
                    "render_writes": render_writes,
                    "after_render": after_render,
                    "needs_syncing": needs_syncing,
                    "out_len": len(out),
                    "out_nonzero": any(out),
                    "sync_status": sync_status,
                    "fov_num_keys": fov_num_keys,
                    "synced": synced,
                }
            else:
                raise ValueError(f"Unknown mode: {mode}")
        finally:
            lib.fixture_close()
            lib.fixture_reset_after_unload()

    result_path.write_text(json.dumps(report), encoding="utf-8")


@unittest.skipUnless(
    sys.platform == "win32"
    and os.environ.get("GYROFLOW_RESOLVE_TEST_CORE")
    and os.environ.get("GYROFLOW_RESOLVE_TEST_PROJECT"),
    "requires a Windows OpenFX DLL and read-only .gyroflow test project",
)
class ResolveRenderContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.core_src = Path(os.environ["GYROFLOW_RESOLVE_TEST_CORE"]).resolve()
        cls.project_src = Path(os.environ["GYROFLOW_RESOLVE_TEST_PROJECT"]).resolve()
        if not cls.core_src.is_file():
            raise FileNotFoundError(cls.core_src)
        if not cls.project_src.is_file():
            raise FileNotFoundError(cls.project_src)

        cls.tmp = tempfile.TemporaryDirectory(prefix="resolve-contract-")
        tmp_path = Path(cls.tmp.name)
        cls.core_copy = tmp_path / "gyroflow_ofx.dll"
        shutil.copy2(cls.core_src, cls.core_copy)

        environment = build.msvc_environment()
        compiler = shutil.which("cl", path=environment["PATH"])
        if not compiler:
            raise RuntimeError("MSVC x64 compiler not found")
        cls.fixture_path = tmp_path / "resolve_contract_host.dll"
        subprocess.run(
            [
                compiler,
                "/nologo",
                "/std:c++17",
                "/EHsc",
                "/O2",
                "/utf-8",
                "/LD",
                str(ROOT / "tests/fixtures/resolve_contract_host.cpp"),
                "/I",
                str(build.openfx_headers(environment)),
                f"/Fo:{tmp_path / 'host.obj'}",
                f"/Fe:{cls.fixture_path}",
            ],
            cwd=tmp_path,
            env=environment,
            check=True,
            capture_output=True,
        )

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def _run_subprocess_case(self, mode, **extra):
        with tempfile.TemporaryDirectory(prefix=f"resolve-{mode}-") as ipc_dir:
            ipc_path = Path(ipc_dir)
            spec_path = ipc_path / "spec.json"
            result_path = ipc_path / "result.json"
            spec = {
                "mode": mode,
                "core_copy": str(self.core_copy),
                "fixture_path": str(self.fixture_path),
                "project_src": str(self.project_src),
                "result_path": str(result_path),
                **extra,
            }
            spec_path.write_text(json.dumps(spec), encoding="utf-8")
            proc = subprocess.run(
                [sys.executable, str(Path(__file__).resolve()), "--run-case", str(spec_path)],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            return json.loads(result_path.read_text(encoding="utf-8"))

    def test_optional_and_unknown_actions_return_reply_default(self):
        report = self._run_subprocess_case("optional_actions", strict=True)
        self.assertEqual(report["create_status"], 0)
        for action, status in report["statuses"].items():
            self.assertEqual(status, 14, action)

    def test_four_cases_zero_render_writes_and_sync_flush(self):
        output_hashes = {}
        for case_name, strict, prebound in (
            ("accepted", False, False),
            ("rejected", True, False),
            ("accepted-prebound", False, True),
            ("rejected-prebound", True, True),
        ):
            with self.subTest(case=case_name):
                report = self._run_subprocess_case(
                    "render_case",
                    strict=strict,
                    prebound=prebound,
                    do_sync=(case_name == "rejected"),
                )
                self.assertEqual(report["import_status"], 0, case_name)
                self.assertEqual(report["create_status"], 0, case_name)
                after_create = report["after_create"]
                for p in ("OutputWidth", "OutputHeight", "OutputSizeSwap", "OutputSizeToTimeline"):
                    self.assertFalse(after_create["parameters"][p]["enabled"], f"{case_name}:{p} after CreateInstance")

                self.assertEqual(report["render_status"], 0, f"{case_name}:Render failed")
                self.assertEqual(report["render_writes"], [], f"{case_name}:Render wrote to host")
                self.assertEqual(report["after_render"]["forbidden_writes"], 0, case_name)
                self.assertEqual(report["needs_syncing"], 1, f"{case_name}:NeedsSyncing not set")
                self.assertGreater(report["out_len"], 0, case_name)
                self.assertTrue(report["out_nonzero"], f"{case_name}:output buffer stays zero")
                output_hashes[case_name] = report["out_sha256"]

                if case_name == "rejected":
                    self.assertEqual(report["sync_status"], 0)
                    synced = report["synced"]
                    self.assertEqual(synced["forbidden_writes"], 0)
                    params = synced["parameters"]
                    self.assertEqual(params["ProjectPath"]["value"], str(self.project_src))
                    self.assertEqual(params["LoadedProject"]["value"], self.project_src.name)
                    self.assertNotEqual(params["LoadedLens"]["value"], "")
                    self.assertNotEqual(params["Status"]["value"], "")
                    self.assertAlmostEqual(params["ZoomLimit"]["value"], 180.0, places=4)
                    self.assertFalse(params["UseDynamicZoom"]["enabled"])
                    self.assertNotEqual(
                        params["OpenGyroflow"]["label"],
                        after_create["parameters"]["OpenGyroflow"]["label"],
                    )
                    for p in ("OutputWidth", "OutputHeight", "OutputSizeSwap", "OutputSizeToTimeline"):
                        self.assertFalse(params[p]["enabled"], p)

        self.assertEqual(len(set(output_hashes.values())), 1, output_hashes)

    def test_user_edit_before_sync_is_preserved_during_flush(self):
        report = self._run_subprocess_case("user_edit_before_sync", strict=True)
        self.assertEqual(report["create_status"], 0)
        self.assertEqual(report["render_status"], 0)
        self.assertEqual(report["render_writes"], [])
        self.assertEqual(report["needs_syncing"], 1)
        self.assertEqual(report["import_status"], 0)
        self.assertEqual(report["notify_status"], 0)

        after = report["after"]
        self.assertEqual(after["forbidden_writes"], 0)
        self.assertAlmostEqual(after["parameters"]["Smoothness"]["value"], 48.0, places=6)
        self.assertEqual(after["parameters"]["ProjectPath"]["value"], str(self.project_src))
        self.assertEqual(after["parameters"]["LoadedProject"]["value"], self.project_src.name)

    def test_keyframed_project_renders_without_writes_then_flushes_keys(self):
        report = self._run_subprocess_case("keyframed_project", strict=True)
        self.assertEqual(report["create_status"], 0)
        self.assertEqual(report["render_status"], 0)
        self.assertEqual(report["render_writes"], [])
        self.assertEqual(report["after_render"]["forbidden_writes"], 0)
        self.assertEqual(report["needs_syncing"], 1)
        self.assertGreater(report["out_len"], 0)
        self.assertTrue(report["out_nonzero"])

        self.assertEqual(report["sync_status"], 0)
        self.assertEqual(report["synced"]["forbidden_writes"], 0)
        self.assertGreater(report["fov_num_keys"], 0)
        self.assertTrue(report["synced"]["parameters"]["UseGyroflowsKeyframes"]["value"])


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--run-case":
        _run_case_worker(sys.argv[2])
    else:
        unittest.main()
