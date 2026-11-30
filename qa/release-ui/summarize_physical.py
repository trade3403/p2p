"""Offline paired performance-series validator. No device access or recording."""
import argparse
import json
import math
from datetime import datetime, timedelta
from pathlib import Path

MIN_WINDOW_MS = 10_000
MAX_GAP_MS = 4_000
MAX_SAMPLES = 300


def require(condition, label):
    if not condition:
        raise ValueError(label)


def uint(value, label):
    require(type(value) is int and value >= 0, label)
    return value


def utc(value):
    require(isinstance(value, str), "missing UTC timestamp")
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        raise ValueError("invalid UTC timestamp") from None
    require(parsed.utcoffset() == timedelta(0), "timestamp not UTC")
    return parsed


def phase(metrics, role):
    if role == "host":
        if metrics.get("host_running") is not True:
            return "unknown"
        if metrics.get("host_lan_active") is True:
            return "lan"
        if (metrics.get("host_lan_active") is False
                and metrics.get("host_relay_socket_open") is True):
            return "relay"
    elif metrics.get("viewer_connected") is True:
        return {"lan_video": "lan", "relay_video": "relay"}.get(
            metrics.get("viewer_transport_phase"), "unknown")
    return "unknown"


def summarize_resources(samples, role):
    # Optional for legacy exports; missing data is never converted to zero.
    cpu = []
    rss = []
    for sample in samples:
        m = sample["metrics"]
        t = sample["elapsed_ms"]
        for key, dest in (("process_cpu_ms", cpu), ("process_rss_bytes", rss)):
            value = m.get(key)
            if value is not None:
                uint(value, "invalid resource counter: " + key)
                require(key != "process_rss_bytes" or value > 0, "invalid RSS")
            dest.append((t, value))
    known_cpu = [(t, v) for t, v in cpu if v is not None]
    require(all(b[1] >= a[1] for a, b in zip(known_cpu, known_cpu[1:])), "process CPU reset")
    rates = [(b[1]-a[1])*100/(b[0]-a[0]) for a,b in zip(cpu,cpu[1:])
             if a[1] is not None and b[1] is not None]
    memory = [v for _,v in rss if v is not None]
    complete_cpu = len(known_cpu) == len(samples)
    result = {
        "process_cpu_sample_count": len(known_cpu),
        "process_cpu_interval_count": len(rates),
        "process_cpu_one_core_percent_mean": (
            (cpu[-1][1]-cpu[0][1])*100/(cpu[-1][0]-cpu[0][0]) if complete_cpu else None),
        "process_cpu_one_core_percent_max_observed": max(rates, default=None),
        "process_rss_sample_count": len(memory),
        "process_rss_min_bytes": min(memory, default=None),
        "process_rss_max_bytes": max(memory, default=None),
        "process_gpu_utilization_percent": None,
    }
    if role == "viewer":
        enums = {
            "video_encoder": ("Media Foundation D3D11 texture", "Media Foundation hardware",
                              "OpenH264 software", "JPEG"),
            "capture_backend": ("DXGI", "screenshots compatibility"),
            "decoder_backend_class": ("hardware", "software"),
            "full_hd_state": ("legacy", "requested", "active", "downgraded"),
        }
        for key, allowed in enums.items():
            values = [s["metrics"].get(key) for s in samples]
            require(all(v is None or v in allowed for v in values), "invalid backend class")
            result[key + "_sample_counts"] = {v: values.count(v) for v in allowed if v in values}
            result[key + "_missing_samples"] = values.count(None)
    return result


def analyze(series, role, transport):
    require(role in ("host", "viewer") and transport in ("lan", "relay"), "invalid role or transport")
    require(isinstance(series, dict) and type(series.get("schema_version")) is int
            and series["schema_version"] == 1
            and series.get("sample_kind") == role + "_series", "wrong series schema or role")
    started = utc(series.get("started_at_utc"))
    require(type(series.get("nominal_interval_ms")) is int
            and series["nominal_interval_ms"] == 2000
            and type(series.get("sample_limit")) is int
            and series["sample_limit"] == MAX_SAMPLES, "unexpected sampling configuration")
    require(series.get("stop_reason") in ("user", "manual", "sample_limit", "user_stop"),
            "series not explicitly completed")
    samples = series.get("samples")
    require(isinstance(samples, list) and 2 <= len(samples) <= MAX_SAMPLES, "invalid sample count")
    counters = [f"{role}_{path}_video_{unit}" for path in ("lan", "relay")
                for unit in ("bytes", "frames")]
    sockets = "host_relay_socket_opens" if role == "host" else "relay_socket_opens"
    counters.append(sockets)
    if role == "viewer":
        counters.extend(["avc_rendered_frames", "avc_decoder_drops", "relay_retry_events"])
    else:
        counters.append("host_relay_suppressed_frames")
    points = []
    rtts = []
    output_rates = []
    for sample in samples:
        require(isinstance(sample, dict) and type(sample.get("schema_version")) is int
                and sample["schema_version"] == 1
                and sample.get("sample_kind") == role + "_snapshot", "invalid sample schema")
        elapsed = uint(sample.get("elapsed_ms"), "invalid elapsed time")
        stamp = utc(sample.get("captured_at_utc"))
        require(stamp >= started, "sample UTC before start")
        m = sample.get("metrics")
        require(isinstance(m, dict) and phase(m, role) == transport, "unexpected observed transport")
        if role == "viewer":
            require(m.get("active_video_codec") == "H264", "viewer not reporting active AVC")
            require(m.get("avc_decoder_recovering") is False, "decoder recovery or missing state")
            rtt = m.get("rtt_ms")
            require(type(rtt) in (int, float) and math.isfinite(rtt) and rtt >= 0, "invalid RTT")
            rtts.append(rtt)
        values = {key: uint(m.get(key), "missing or invalid counter: " + key) for key in counters}
        points.append((elapsed, stamp, values))
    active = f"{role}_{transport}_video_"
    other = f"{role}_{'relay' if transport == 'lan' else 'lan'}_video_"
    totals = {key: 0 for key in counters}
    for (a_ms, a_utc, a), (b_ms, b_utc, b) in zip(points, points[1:]):
        require(0 < b_ms - a_ms <= MAX_GAP_MS, "nonmonotonic sample or long sampling gap")
        require(b_utc >= a_utc, "wall clock moved backwards")
        delta = {key: b[key] - a[key] for key in counters}
        require(all(v >= 0 for v in delta.values()), "counter reset")
        require(delta[active + "bytes"] > 0 and delta[active + "frames"] > 0,
                "no active video progress")
        require(delta[other + "bytes"] == delta[other + "frames"] == 0,
                "inactive transport carried video")
        require(delta[sockets] == 0, "relay socket opened during stable window")
        if role == "viewer":
            require(delta["avc_rendered_frames"] > 0, "no AVC decoder output")
            require(delta["relay_retry_events"] == 0, "relay retry during stable window")
            output_rates.append(delta["avc_rendered_frames"] * 1000 / (b_ms - a_ms))
        for key, value in delta.items():
            totals[key] += value
    duration = points[-1][0] - points[0][0]
    require(duration >= MIN_WINDOW_MS, "stable observation shorter than ten seconds")
    result = {
        "sample_count": len(points),
        "duration_ms": duration,
        "counter_deltas": totals,
        "active_encrypted_video_bps": totals[active + "bytes"] * 8000 / duration,
        "active_video_packets_per_second": totals[active + "frames"] * 1000 / duration,
        "max_sample_gap_ms": max(b[0] - a[0] for a, b in zip(points, points[1:])),
    }
    if role == "viewer":
        result.update(avc_output_per_second=totals["avc_rendered_frames"] * 1000 / duration,
                      avc_output_interval_count=len(output_rates),
                      avc_output_interval_min_per_second=min(output_rates),
                      avc_output_interval_max_per_second=max(output_rates),
                      avc_output_intervals_below_30=sum(rate < 30 for rate in output_rates),
                      rtt_observation_min_ms=min(rtts), rtt_observation_max_ms=max(rtts),
                      rtt_observation_mean_ms=sum(rtts) / len(rtts),
                      rtt_observation_count=len(rtts),
                      rtt_observation_p95_ms=sorted(rtts)[math.ceil(.95 * len(rtts))-1])
    result["resources"] = summarize_resources(samples, role)
    if role == "viewer":
        # Report coincident backend observations only, not independent device proof.
        joint = sum(s["metrics"].get("video_encoder") in (
            "Media Foundation D3D11 texture", "Media Foundation hardware")
            and s["metrics"].get("decoder_backend_class") == "hardware" for s in samples)
        dimensions = []
        for s in samples:
            m = s["metrics"]
            w, h = m.get("avc_output_width"), m.get("avc_output_height")
            require((w is None and h is None) or
                    (type(w) is int and type(h) is int and 0 < w <= 8192 and 0 < h <= 8192),
                    "invalid AVC output dimensions")
            dimensions.append(None if w is None else (w, h))
        result["avc_output_size_missing_samples"] = dimensions.count(None)
        result["avc_output_size_sample_counts"] = {
            f"{w}x{h}": dimensions.count((w, h))
            for w, h in sorted(set(v for v in dimensions if v is not None))
        }
        result["avc_full_hd_samples"] = dimensions.count((1920, 1080))
        result["joint_hardware_backend_samples"] = joint
        result["joint_hardware_backend_all_samples"] = joint == len(samples)
        negotiation = [s["metrics"].get("full_hd_negotiation") for s in samples]
        require(all(v is None or type(v) is bool for v in negotiation), "invalid Full HD capability")
        result["full_hd_negotiation_supported_samples"] = sum(v is True for v in negotiation)
        result["full_hd_negotiation_missing_samples"] = sum(v is None for v in negotiation)
    return result, points[0][1], points[-1][1]


def summarize_gpu(report, host_start=None, host_end=None):
    """Separate local process GPU engine observations, never whole-adapter load."""
    require(isinstance(report, dict) and type(report.get("schema_version")) is int
            and report["schema_version"] == 1
            and report.get("sample_kind") == "windows_process_gpu_engine_series"
            and report.get("source") == "windows_cim_formatted_gpu_engine"
            and report.get("target_identity_stable") is True, "invalid GPU report")
    interval = uint(report.get("nominal_interval_ms"), "invalid GPU interval")
    require(1000 <= interval <= 4000, "invalid GPU interval")
    samples = report.get("samples")
    require(isinstance(samples, list) and 2 <= len(samples) <= MAX_SAMPLES, "invalid GPU sample count")
    statuses = {"measured": 0, "no_matching_engine": 0, "provider_unavailable": 0}
    maxima = []
    encode_maxima = []
    encode_field_samples = 0
    points = []
    for sample in samples:
        require(isinstance(sample, dict), "invalid GPU sample")
        elapsed = uint(sample.get("elapsed_ms"), "invalid GPU elapsed")
        stamp = utc(sample.get("captured_at_utc"))
        query = uint(sample.get("query_duration_ms"), "invalid GPU query duration")
        require(query <= elapsed, "GPU query starts before collection")
        if points:
            require(elapsed > points[-1][0] and stamp >= points[-1][1]
                    and query <= elapsed-points[-1][0], "invalid GPU sample order")
        status = sample.get("status")
        require(isinstance(status, str) and status in statuses, "invalid GPU status")
        values = sample.get("engine_percentages")
        require(isinstance(values, list) and all(type(v) is int and 0 <= v <= 100 for v in values),
                "invalid GPU engine percent")
        require(bool(values) == (status == "measured"), "GPU status contradicts samples")
        statuses[status] += 1
        if values:
            maxima.append(max(values))
        if "video_encode_engine_percentages" in sample:
            encode_field_samples += 1
            enc = sample["video_encode_engine_percentages"]
            require(isinstance(enc, list) and all(type(v) is int and 0 <= v <= 100 for v in enc),
                    "invalid video encode engine percent")
            remaining = list(values)
            for value in enc:
                require(value in remaining, "encode engine not in process observations")
                remaining.remove(value)
            if enc:
                encode_maxima.append(max(enc))
        points.append((elapsed, stamp))
    overlap = None
    if host_start is not None and host_end is not None:
        overlap = max(0, int((min(host_end, points[-1][1]) -
                              max(host_start, points[0][1])).total_seconds() * 1000))
    return {
        "scope": "selected Windows process, maximum reported individual GPU engine instance; not total GPU utilization",
        "source": "windows_cim_formatted_gpu_engine",
        "sample_count": len(points),
        "status_counts": statuses,
        "duration_ms": points[-1][0] - points[0][0],
        "max_sample_gap_ms": max(b[0]-a[0] for a,b in zip(points, points[1:])),
        "measured_engine_max_percent_min": min(maxima, default=None),
        "measured_engine_max_percent_max": max(maxima, default=None),
        "measured_engine_max_percent_sample_mean": sum(maxima)/len(maxima) if maxima else None,
        "video_encode_field_sample_count": encode_field_samples,
        "video_encode_engine_sample_count": len(encode_maxima),
        "video_encode_engine_positive_sample_count": sum(v > 0 for v in encode_maxima),
        "video_encode_engine_max_percent": max(encode_maxima, default=None),
        "host_utc_overlap_hint_ms": overlap,
        "host_process_identity_independently_verified": False,
    }


def hardware_encode_checks(viewer, gpu, host_start, host_end, viewer_start, viewer_end):
    """Conservative diagnostic gate; not independent hardware provenance."""
    start = max(host_start, viewer_start)
    end = min(host_end, viewer_end)
    observed = [] if gpu is None else [
        s for s in gpu["samples"] if start <= utc(s["captured_at_utc"]) <= end
    ]
    positive = sum(any(v > 0 for v in s.get("video_encode_engine_percentages", []))
                   for s in observed)
    counts = viewer["resources"]["video_encoder_sample_counts"]
    hardware_count = sum(counts.get(name, 0) for name in
                         ("Media Foundation D3D11 texture", "Media Foundation hardware"))
    checks = {
        "all_viewer_samples_report_hardware_encoder": hardware_count == viewer["sample_count"],
        "paired_utc_window_at_least_10_seconds": (end-start).total_seconds() >= 10,
        "overlapping_gpu_samples_at_least_two": len(observed) >= 2,
        "overlapping_gpu_fields_complete": bool(observed) and all(
            "video_encode_engine_percentages" in s for s in observed),
        "overlapping_positive_encode_samples_at_least_two": positive >= 2,
    }
    return {"checks": checks, "passed": all(checks.values()),
            "overlapping_gpu_sample_count": len(observed),
            "overlapping_positive_encode_sample_count": positive,
            "physical_device_acceptance_verified": False}


def summarize(host, viewer, transport, host_gpu=None):
    h, hs, he = analyze(host, "host", transport)
    v, vs, ve = analyze(viewer, "viewer", transport)
    if host_gpu is not None:
        h["external_gpu_engine_observations"] = summarize_gpu(host_gpu, hs, he)
    # UTC is only a rough correlation aid; device clocks are not synchronized here.
    overlap = max(0, int((min(he, ve) - max(hs, vs)).total_seconds() * 1000))
    hardware_gate = hardware_encode_checks(v, host_gpu, hs, he, vs, ve)
    full_hd_checks = {
        "hardware_encode_diagnostic_gate_passed": hardware_gate["passed"],
        "all_samples_report_joint_hardware_backends": v["joint_hardware_backend_all_samples"],
        "all_samples_report_1920x1080_output": v["avc_full_hd_samples"] == v["sample_count"],
        "average_decoder_output_at_least_30": v["avc_output_per_second"] >= 30,
        "every_observed_interval_at_least_30": v["avc_output_intervals_below_30"] == 0,
    }
    lan_checks = {
        "lan_transport_observed": transport == "lan",
        "paired_utc_overlap_at_least_10_seconds": overlap >= MIN_WINDOW_MS,
        "host_relay_video_bytes_zero": h["counter_deltas"]["host_relay_video_bytes"] == 0,
        "viewer_relay_video_bytes_zero": v["counter_deltas"]["viewer_relay_video_bytes"] == 0,
        "host_relay_suppression_observed": h["counter_deltas"]["host_relay_suppressed_frames"] > 0,
    }
    return {
        "schema_version": 1,
        "scope": "imported diagnostic series; device provenance and same session not independently verified",
        "transport": transport,
        "stable_observation_checks_passed": True,
        "physical_device_acceptance_verified": False,
        "recording_enabled": False,
        "utc_overlap_hint_ms": overlap,
        "lan_video_diagnostics": {
            "observed_lan_window": transport == "lan",
            "host_relay_video_bytes_delta": h["counter_deltas"]["host_relay_video_bytes"],
            "viewer_relay_video_bytes_delta": v["counter_deltas"]["viewer_relay_video_bytes"],
            "host_relay_suppressed_frames_delta": h["counter_deltas"]["host_relay_suppressed_frames"],
            "paired_utc_overlap_at_least_10_seconds": overlap >= MIN_WINDOW_MS,
            "viewer_rtt_p95_ms": v["rtt_observation_p95_ms"],
            "viewer_rtt_sample_count": v["rtt_observation_count"],
            "rtt_scope": "sampled diagnostic RTT, not display or one-way latency",
        },
        "lan_diagnostic_gate": {"checks": lan_checks, "passed": all(lan_checks.values())},
        "release_diagnostic_readiness": {
            "passed": all(full_hd_checks.values()) and all(lan_checks.values()),
            "physical_display_latency_verified": False,
            "physical_display_fps_verified": False,
            "24_hour_soak_verified": False,
            "release_acceptance_verified": False,
        },
        "hardware_encode_diagnostic_gate": hardware_gate,
        "full_hd_30_diagnostic_gate": {"checks": full_hd_checks,
            "passed": all(full_hd_checks.values()), "physical_device_acceptance_verified": False},
        "host": h,
        "viewer": v,
        "limitations": [
            "Endpoint observations cannot exclude transitions between samples.",
            "Host and viewer windows are independent; UTC overlap does not establish synchronization or session identity.",
            "Video counters are application transport counters, not NIC traffic; packet rate and decoder output are not display FPS.",
            "RTT is not display latency. Process CPU uses one-core percent (may exceed 100); RSS is not total system RAM. Aggregate GPU utilization unavailable; optional Windows GPU-engine observations are separately scoped.",
            "Full HD policy state and negotiation capability are reported diagnostics, not measured output dimensions or display FPS.",
            "Interval AVC output is derived from decoder counters; below-30 intervals are descriptive, not a display-FPS acceptance gate.",
            "VideoEncode engine observations are optional process-scoped CIM counters, not proof of the codec, session or physical GPU identity.",
            "Backend classes are reported observations, not independent hardware provenance; host encoder classification is viewer metadata, not a global host backend.",
        ],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", required=True, type=Path)
    parser.add_argument("--viewer", required=True, type=Path)
    parser.add_argument("--transport", required=True, choices=("lan", "relay"))
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--host-gpu", type=Path)
    parser.add_argument("--require-hardware-encode", action="store_true",
                        help="Require hardware encoder observations and overlapping positive VideoEncode samples")
    parser.add_argument("--require-full-hd-30", action="store_true",
                        help="Require observed 1920x1080, hardware backends and decoder output >=30/s")
    parser.add_argument("--require-release-diagnostics", action="store_true",
                        help="Require Full HD 30 and LAN diagnostic gates; not release certification")
    args = parser.parse_args()
    inputs = [args.host, args.viewer] + ([args.host_gpu] if args.host_gpu else [])
    if args.output.resolve() in [p.resolve() for p in inputs]:
        parser.error("output must not overwrite either input")
    try:
        gpu = json.loads(args.host_gpu.read_text(encoding="utf-8-sig")) if args.host_gpu else None
        require(not args.host_gpu or isinstance(gpu, dict), "missing GPU report")
        result = summarize(json.loads(args.host.read_text(encoding="utf-8-sig")),
                           json.loads(args.viewer.read_text(encoding="utf-8-sig")), args.transport, gpu)
    except (ValueError, TypeError, OSError, OverflowError):
        # Do not print raw report values or paths. No partial success report.
        parser.exit(1, "Invalid or incomplete paired diagnostic evidence.\n")
    args.output.write_text(json.dumps(result, indent=2, allow_nan=False) + "\n", encoding="utf-8")
    if args.require_hardware_encode and not result["hardware_encode_diagnostic_gate"]["passed"]:
        parser.exit(2, "Hardware encode diagnostic gate not satisfied. See summary.\n")
    if args.require_full_hd_30 and not result["full_hd_30_diagnostic_gate"]["passed"]:
        parser.exit(2, "Full HD 30 diagnostic gate not satisfied. See summary.\n")
    if args.require_release_diagnostics and not result["release_diagnostic_readiness"]["passed"]:
        parser.exit(2, "Release diagnostic gates not satisfied. See summary.\n")


if __name__ == "__main__":
    main()
