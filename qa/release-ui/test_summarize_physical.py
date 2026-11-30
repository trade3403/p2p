"""Synthetic unit cases only; never physical performance evidence."""
import unittest
from datetime import datetime, timedelta, timezone
from summarize_physical import summarize, summarize_gpu


def series(role, transport="lan"):
    started = datetime(2026, 1, 1, tzinfo=timezone.utc)
    result = dict(schema_version=1, sample_kind=role+"_series",
                  started_at_utc=started.isoformat(), nominal_interval_ms=2000,
                  sample_limit=300, stop_reason="user", samples=[], analysis={"untrusted": True})
    for i in range(6):
        m = dict()
        for path in ("lan", "relay"):
            m[role+"_"+path+"_video_bytes"] = 100+i*1000 if path == transport else 50
            m[role+"_"+path+"_video_frames"] = 10+i*4 if path == transport else 5
        if role == "host":
            m.update(host_running=True, host_lan_active=transport=="lan",
                     host_relay_socket_open=True, host_relay_socket_opens=1,
                     host_relay_suppressed_frames=i if transport=="lan" else 0)
        else:
            m.update(viewer_connected=True, viewer_transport_phase=transport+"_video",
                     active_video_codec="H264", avc_decoder_recovering=False,
                     relay_socket_opens=1, relay_retry_events=0, avc_rendered_frames=10+i*3,
                     avc_decoder_drops=0, rtt_ms=10+i)
        m["private"] = "SECRET_MARKER"
        result["samples"].append(dict(schema_version=1, sample_kind=role+"_snapshot",
            captured_at_utc=(started+timedelta(seconds=i*2)).isoformat(),
            elapsed_ms=i*2000, metrics=m))
    return result


def gpu_series():
    return dict(schema_version=1, sample_kind="windows_process_gpu_engine_series",
                source="windows_cim_formatted_gpu_engine", target_identity_stable=True,
                nominal_interval_ms=2000, samples=[
        dict(elapsed_ms=10+i*2100, captured_at_utc=f"2026-01-01T00:00:0{i*2}Z",
             query_duration_ms=10, status=status, engine_percentages=values)
        for i,(status,values) in enumerate([
            ("measured",[0,0]), ("measured",[20,60]), ("no_matching_engine",[]),
            ("provider_unavailable",[])])])


class PairedSeriesTests(unittest.TestCase):
    def test_gpu_engine_observations_do_not_sum_engines(self):
        r = summarize(series("host"),series("viewer"),"lan",gpu_series())
        g = r["host"]["external_gpu_engine_observations"]
        self.assertEqual(g["measured_engine_max_percent_max"],60)
        self.assertEqual(g["measured_engine_max_percent_min"],0)
        self.assertEqual(g["measured_engine_max_percent_sample_mean"],30)
        self.assertEqual(g["status_counts"]["measured"],2)
        self.assertEqual(g["host_utc_overlap_hint_ms"],6000)
        self.assertFalse(g["host_process_identity_independently_verified"])
        self.assertIsNone(r["viewer"]["resources"]["process_gpu_utilization_percent"])

    def test_video_encode_engine_subset_and_missing(self):
        g=gpu_series()
        g["samples"][0]["video_encode_engine_percentages"]=[0]
        g["samples"][1]["video_encode_engine_percentages"]=[20]
        g["samples"][2]["video_encode_engine_percentages"]=[]
        r=summarize_gpu(g)
        self.assertEqual(r["video_encode_field_sample_count"],3)
        self.assertEqual(r["video_encode_engine_sample_count"],2)
        self.assertEqual(r["video_encode_engine_positive_sample_count"],1)
        self.assertEqual(r["video_encode_engine_max_percent"],20)
        for invalid in ([99], [20,20], [True], None):
            g["samples"][1]["video_encode_engine_percentages"]=invalid
            with self.assertRaises(ValueError):
                summarize_gpu(g)
        self.assertIsNone(summarize_gpu(gpu_series())["video_encode_engine_max_percent"])

    def test_hardware_encode_gate_requires_overlapping_positive_samples(self):
        h,v,g=series("host"),series("viewer"),gpu_series()
        for s in v["samples"]:
            s["metrics"]["video_encoder"]="Media Foundation hardware"
        for s in g["samples"]:
            s.update(status="measured",engine_percentages=[10],
                     video_encode_engine_percentages=[10])
        gate=lambda: summarize(h,v,"lan",g)["hardware_encode_diagnostic_gate"]
        self.assertTrue(gate()["passed"])
        self.assertFalse(gate()["physical_device_acceptance_verified"])
        v["samples"][2]["metrics"]["video_encoder"]="OpenH264 software"
        self.assertFalse(gate()["passed"])
        v["samples"][2]["metrics"]["video_encoder"]="Media Foundation hardware"
        for s in g["samples"]:
            s["captured_at_utc"]=s["captured_at_utc"].replace("T00:", "T01:")
        self.assertFalse(gate()["passed"])
        self.assertFalse(summarize(h,v,"lan")["hardware_encode_diagnostic_gate"]["passed"])

    def test_full_hd_30_gate(self):
        h,v,g=series("host"),series("viewer"),gpu_series()
        for i,s in enumerate(v["samples"]):
            s["metrics"].update(video_encoder="Media Foundation hardware",
                decoder_backend_class="hardware", avc_output_width=1920,
                avc_output_height=1080, avc_rendered_frames=10+i*60)
        for s in g["samples"]:
            s.update(status="measured",engine_percentages=[10],
                     video_encode_engine_percentages=[10])
        def gate():
            return summarize(h,v,"lan",g)["full_hd_30_diagnostic_gate"]
        self.assertTrue(gate()["passed"])
        self.assertFalse(gate()["physical_device_acceptance_verified"])
        v["samples"][2]["metrics"]["avc_output_height"]=720
        self.assertFalse(gate()["passed"])
        v["samples"][2]["metrics"]["avc_output_height"]=1080
        v["samples"][2]["metrics"]["avc_rendered_frames"]-=1
        self.assertFalse(gate()["passed"])
        v["samples"][2]["metrics"]["avc_output_height"]=None
        with self.assertRaises(ValueError):
            gate()

    def test_release_diagnostic_readiness_is_not_certification(self):
        h,v,g=series("host"),series("viewer"),gpu_series()
        for i,s in enumerate(v["samples"]):
            s["metrics"].update(video_encoder="Media Foundation hardware",
                decoder_backend_class="hardware", avc_output_width=1920,
                avc_output_height=1080, avc_rendered_frames=10+i*60)
        for s in g["samples"]:
            s.update(status="measured",engine_percentages=[10],
                     video_encode_engine_percentages=[10])
        r=summarize(h,v,"lan",g)["release_diagnostic_readiness"]
        self.assertTrue(r["passed"])
        self.assertFalse(r["release_acceptance_verified"])
        self.assertFalse(r["physical_display_latency_verified"])
        self.assertFalse(r["24_hour_soak_verified"])
        for s in h["samples"]:
            s["metrics"]["host_relay_suppressed_frames"]=0
        self.assertFalse(summarize(h,v,"lan",g)["release_diagnostic_readiness"]["passed"])
        self.assertFalse(summarize(h,v,"lan")["release_diagnostic_readiness"]["passed"])

    def test_unavailable_gpu_is_not_zero(self):
        g=gpu_series()
        for s in g["samples"]:
            s.update(status="provider_unavailable",engine_percentages=[])
        r=summarize_gpu(g)
        self.assertIsNone(r["measured_engine_max_percent_max"])
        self.assertEqual(r["status_counts"]["provider_unavailable"],4)

    def test_bad_gpu_evidence(self):
        for change in (
            lambda g:g.update(target_identity_stable=False),
            lambda g:g["samples"][1].update(engine_percentages=[101]),
            lambda g:g["samples"][1].update(engine_percentages=[True]),
            lambda g:g["samples"][1].update(engine_percentages=[]),
            lambda g:g["samples"][1].update(status="no_matching_engine"),
            lambda g:g["samples"][1].update(elapsed_ms=10),
            lambda g:g["samples"][1].update(query_duration_ms=2200),
        ):
            g=gpu_series()
            change(g)
            with self.assertRaises(ValueError):
                summarize_gpu(g)

    def test_lan_video_diagnostics_and_rtt_nearest_rank(self):
        h,v=series("host"),series("viewer")
        for i,s in enumerate(v["samples"]):
            s["metrics"]["rtt_ms"]=[3,4,5,6,7,80][i]
        r=summarize(h,v,"lan")["lan_video_diagnostics"]
        self.assertTrue(r["observed_lan_window"])
        self.assertTrue(r["paired_utc_overlap_at_least_10_seconds"])
        self.assertEqual(r["host_relay_video_bytes_delta"],0)
        self.assertEqual(r["viewer_relay_video_bytes_delta"],0)
        self.assertEqual(r["host_relay_suppressed_frames_delta"],5)
        self.assertEqual(r["viewer_rtt_p95_ms"],80)
        self.assertEqual(r["viewer_rtt_sample_count"],6)
        r=summarize(series("host","relay"),series("viewer","relay"),"relay")["lan_video_diagnostics"]
        self.assertFalse(r["observed_lan_window"])
        self.assertGreater(r["host_relay_video_bytes_delta"],0)

    def test_both_transports(self):
        for transport in ("lan", "relay"):
            r = summarize(series("host",transport),series("viewer",transport),transport)
            self.assertEqual(r["host"]["active_encrypted_video_bps"],4000)
            self.assertEqual(r["viewer"]["avc_output_per_second"],1.5)
            self.assertEqual(r["utc_overlap_hint_ms"],10000)
            self.assertFalse(r["physical_device_acceptance_verified"])
            self.assertNotIn("SECRET_MARKER",str(r))
            self.assertNotIn("untrusted",str(r))

    def test_measured_resource_arithmetic_and_missing(self):
        h,v=series("host"),series("viewer")
        for i,s in enumerate(v["samples"]):
            s["metrics"].update(process_cpu_ms=100+i*3000, process_rss_bytes=4096+i*1024,
                video_encoder="OpenH264 software", capture_backend="DXGI",
                decoder_backend_class="software", process_gpu_utilization_percent=99)
        r=summarize(h,v,"lan")
        self.assertEqual(r["viewer"]["resources"]["process_cpu_one_core_percent_mean"],150)
        self.assertEqual(r["viewer"]["resources"]["process_rss_max_bytes"],9216)
        self.assertEqual(r["viewer"]["resources"]["video_encoder_sample_counts"],{"OpenH264 software":6})
        self.assertIsNone(r["viewer"]["resources"]["process_gpu_utilization_percent"])
        self.assertIsNone(r["host"]["resources"]["process_cpu_one_core_percent_mean"])
        v["samples"][2]["metrics"]["process_cpu_ms"]=None
        r=summarize(h,v,"lan")
        self.assertIsNone(r["viewer"]["resources"]["process_cpu_one_core_percent_mean"])
        self.assertEqual(r["viewer"]["resources"]["process_cpu_interval_count"],3)

    def test_invalid_resources(self):
        for key,value in (("process_cpu_ms",True),("process_rss_bytes",0),
                          ("video_encoder","PRIVATE_MARKER"),("decoder_backend_class","unknown")):
            h,v=series("host"),series("viewer")
            v["samples"][1]["metrics"][key]=value
            with self.assertRaises(ValueError):
                summarize(h,v,"lan")
        h,v=series("host"),series("viewer")
        v["samples"][0]["metrics"]["process_cpu_ms"]=100
        v["samples"][2]["metrics"]["process_cpu_ms"]=99
        with self.assertRaises(ValueError):
            summarize(h,v,"lan")

    def test_independent_windows(self):
        h,v=series("host"),series("viewer")
        for i,s in enumerate(v["samples"]):
            s["elapsed_ms"]=i*2100
        r=summarize(h,v,"lan")
        self.assertEqual(r["host"]["duration_ms"],10000)
        self.assertEqual(r["viewer"]["duration_ms"],10500)

    def test_interval_output_and_joint_hardware_observations(self):
        h,v=series("host"),series("viewer")
        counts=[10,70,130,132,192,252]
        for i,s in enumerate(v["samples"]):
            s["metrics"].update(avc_rendered_frames=counts[i],
                video_encoder="Media Foundation D3D11 texture", decoder_backend_class="hardware")
        r=summarize(h,v,"lan")["viewer"]
        self.assertEqual(r["avc_output_interval_count"],5)
        self.assertEqual(r["avc_output_interval_min_per_second"],1)
        self.assertEqual(r["avc_output_interval_max_per_second"],30)
        self.assertEqual(r["avc_output_intervals_below_30"],1)
        self.assertTrue(r["joint_hardware_backend_all_samples"])
        v["samples"][2]["metrics"]["decoder_backend_class"]=None
        r=summarize(h,v,"lan")["viewer"]
        self.assertEqual(r["joint_hardware_backend_samples"],5)
        self.assertFalse(r["joint_hardware_backend_all_samples"])

    def test_full_hd_policy_coverage(self):
        h,v=series("host"),series("viewer")
        for s,state in zip(v["samples"],["legacy","requested","active","active","downgraded",None]):
            s["metrics"].update(full_hd_state=state, full_hd_negotiation=True)
        v["samples"][-1]["metrics"]["full_hd_negotiation"]=None
        r=summarize(h,v,"lan")["viewer"]
        self.assertEqual(r["resources"]["full_hd_state_sample_counts"],
                         {"legacy":1,"requested":1,"active":2,"downgraded":1})
        self.assertEqual(r["resources"]["full_hd_state_missing_samples"],1)
        self.assertEqual(r["full_hd_negotiation_supported_samples"],5)
        self.assertEqual(r["full_hd_negotiation_missing_samples"],1)
        v["samples"][0]["metrics"]["full_hd_negotiation"]=1
        with self.assertRaises(ValueError):
            summarize(h,v,"lan")

    def test_bad_metrics(self):
        for key,value in (("viewer_lan_video_bytes",False),("viewer_lan_video_bytes",None),
                          ("viewer_lan_video_bytes",0),("viewer_lan_video_bytes",2100),
                          ("viewer_relay_video_bytes",51),("viewer_relay_video_frames",6),
                          ("viewer_transport_phase","relay_video"),("active_video_codec","JPEG"),
                          ("avc_rendered_frames",10),("avc_decoder_recovering",True),
                          ("relay_socket_opens",2),("relay_retry_events",1),("rtt_ms",float("nan"))):
            with self.subTest(key=key,value=value):
                h,v=series("host"),series("viewer")
                v["samples"][3]["metrics"][key]=value
                with self.assertRaises(ValueError):
                    summarize(h,v,"lan")

    def test_bad_series(self):
        for mutate in (lambda v: v.update(stop_reason=None),
                       lambda v: v.update(stop_reason="snapshot_failed"),
                       lambda v: v["samples"].pop(),
                       lambda v: v["samples"][3].update(elapsed_ms=12000),
                       lambda v: v["samples"][3].update(elapsed_ms=4000),
                       lambda v: v["samples"][3].update(captured_at_utc="2026-01-01T00:00:01Z"),
                       lambda v: v["samples"][3].update(schema_version=True)):
            h,v=series("host"),series("viewer")
            mutate(v)
            with self.assertRaises(ValueError):
                summarize(h,v,"lan")

    def test_wrong_role_and_transport(self):
        for h,v,mode in ((series("viewer"),series("host"),"lan"),
                         (series("host"),series("viewer","relay"),"lan")):
            with self.assertRaises(ValueError):
                summarize(h,v,mode)


if __name__ == "__main__":
    unittest.main()
