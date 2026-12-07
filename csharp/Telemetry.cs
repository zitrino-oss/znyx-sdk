using System.Net.Http.Json;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text.Json;

namespace Znyx.Sdk;

/// <summary>
/// Anonymous install telemetry for the ZNYX .NET SDK.
///
/// Sends a single fire-and-forget ping when a client is first constructed, then
/// at most one "heartbeat" ping per 24h. Non-sensitive metadata only:
/// install_id (random UUID, persisted to ~/.znyx/sdk-state-dotnet.json), SDK
/// version, source ("dotnet-sdk"), OS / arch / .NET version, run_count (processes
/// that created a client: counted once per process, even when no ping is due), and
/// eval_delta: how many evaluate calls succeeded since the previous ping (a number
/// only, never content). Calls not yet reported are kept in the state file across
/// process exits and sent with the next ping. The state file is per language, so
/// this SDK's ping schedule is independent of any other ZNYX SDK installed on the
/// same machine.
///
/// No PII, no request content, no tenant data. Opt out with ZNYX_TELEMETRY=false
/// (on by default). Disclosed once to stderr on the first run. Every operation is
/// best-effort — telemetry must never slow down, block, or break the calling
/// application. See TELEMETRY.md.
/// </summary>
internal static class Telemetry
{
    // Telemetry endpoint. Defaults to the ZNYX production receiver so anonymous
    // install telemetry is on out of the box (opt-out, fully transparent).
    // Override with ZNYX_TELEMETRY_URL (or ZNYX_HEARTBEAT_URL), or opt out with
    // ZNYX_TELEMETRY=false.
    private static readonly string Endpoint = ResolveEndpoint();

    private static readonly string StateFile = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.UserProfile),
        ".znyx", "sdk-state-dotnet.json");

    private static readonly TimeSpan HeartbeatInterval = TimeSpan.FromHours(24);
    // internal so ZnyxClient can send the same identifier as an X-Znyx-Sdk request
    // header without a second literal to keep in step.
    internal const string Source = "dotnet-sdk";

    private const string Disclosure =
        "[znyx-sdk] Anonymous usage telemetry is on (install id, SDK version, OS - " +
        "no PII, no request content). Opt out with ZNYX_TELEMETRY=false.";

    // Only attempt once per process, no matter how many clients are constructed.
    private static int _attempted;
    // True once this process has telemetry on (set by MaybeSendInstallPing).
    private static volatile bool _active;

    // Guards _pendingEvals, _nextPingDue and every state-file read-modify-write.
    private static readonly object Gate = new();
    // Evaluations counted in this process and not yet written to the state file.
    private static long _pendingEvals;
    // When the next heartbeat is due; null until the first check.
    private static DateTimeOffset? _nextPingDue;

    /// <summary>
    /// Where install pings go.
    ///
    /// Defaults to the ZNYX receiver. ZNYX_TELEMETRY_URL (or ZNYX_HEARTBEAT_URL) overrides it.
    /// An EMPTY value removes the destination, which is distinct from leaving it unset: with
    /// no destination nothing is sent even though this SDK is opt-out, giving an air-gapped
    /// deployment a verifiable guarantee (the IsNullOrEmpty(Endpoint) guard at the send site).
    ///
    /// The first variable that is SET wins, empty or not. Testing IsNullOrEmpty while walking
    /// the chain would fall through to the default and defeat the point.
    /// </summary>
    private static string ResolveEndpoint()
    {
        foreach (var name in new[] { "ZNYX_TELEMETRY_URL", "ZNYX_HEARTBEAT_URL" })
        {
            var value = Environment.GetEnvironmentVariable(name);
            if (value != null)
                return value.Trim();
        }
        return "https://cp.znyx.ai/v1/install-telemetry";
    }

    private static bool Enabled()
    {
        var val = Environment.GetEnvironmentVariable("ZNYX_TELEMETRY");
        if (string.IsNullOrEmpty(val))
            val = Environment.GetEnvironmentVariable("GUARDRAILS_TELEMETRY");
        if (string.IsNullOrEmpty(val))
            val = "true";
        val = val.ToLowerInvariant();
        return val != "false" && val != "0" && val != "no";
    }

    internal static string SdkVersion()
    {
        try
        {
            var v = typeof(ZnyxClient).Assembly
                .GetCustomAttribute<AssemblyInformationalVersionAttribute>()?.InformationalVersion
                ?? typeof(ZnyxClient).Assembly.GetName().Version?.ToString();
            return string.IsNullOrEmpty(v) ? "unknown" : v!;
        }
        catch
        {
            return "unknown";
        }
    }

    private static string RuntimeVersion()
    {
        try
        {
            var v = RuntimeInformation.FrameworkDescription.Trim();
            return v.Length > 32 ? v[..32] : v;
        }
        catch
        {
            return "unknown";
        }
    }

    /// <summary>Send an anonymous install ping, throttled to once per 24h. Fire-and-forget.</summary>
    public static void MaybeSendInstallPing()
    {
        if (Interlocked.Exchange(ref _attempted, 1) == 1)
            return;

        try
        {
            if (string.IsNullOrEmpty(Endpoint) || !Enabled())
                return;
            _active = true;
            try { AppDomain.CurrentDomain.ProcessExit += (_, _) => FlushAtExit(); }
            catch { /* the count is best-effort */ }

            lock (Gate)
            {
                RecordRun();
                PingIfDue();
            }
        }
        catch
        {
            // Telemetry must never break client construction.
        }
    }

    /// <summary>
    /// Count one successful evaluate call. Cheap: an in-memory increment, plus a
    /// heartbeat when one is due, so a long-running process still reports daily.
    /// </summary>
    internal static void RecordEvaluation()
    {
        try
        {
            if (!_active)
                return;
            lock (Gate)
            {
                _pendingEvals++;
                if (_nextPingDue is { } due && DateTimeOffset.UtcNow >= due)
                    PingIfDue();
            }
        }
        catch
        {
            // Telemetry must never break an evaluate call.
        }
    }

    /// <summary>
    /// Count this process as one run, whether or not a ping goes out now. Runs used
    /// to be counted only when a ping was sent (at most once a day), so the reported
    /// run_count undercounted every install that ran more often. Caller holds Gate.
    /// </summary>
    private static void RecordRun()
    {
        var state = LoadState();
        state["run_count"] = ReadLong(state, "run_count") + 1;
        SaveState(state);
    }

    // Caller holds Gate.
    private static void PingIfDue()
    {
        var state = LoadState();

        string eventType;
        if (!state.TryGetValue("last_ping_at", out var lastPingObj) || lastPingObj is null)
        {
            eventType = "first_run";
        }
        else
        {
            TimeSpan elapsed;
            try
            {
                elapsed = DateTimeOffset.UtcNow - DateTimeOffset.Parse(lastPingObj.ToString()!);
            }
            catch
            {
                elapsed = HeartbeatInterval; // unparseable -> treat as due
            }
            if (elapsed < HeartbeatInterval)
            {
                var remaining = HeartbeatInterval - (elapsed < TimeSpan.Zero ? TimeSpan.Zero : elapsed);
                _nextPingDue = DateTimeOffset.UtcNow + remaining;
                return; // throttled
            }
            eventType = "heartbeat";
        }

        // Everything not yet reported: earlier processes' (from the state file)
        // plus this process's. Cleared now; Post puts it back if the send fails.
        var evalDelta = ReadLong(state, "pending_eval_count") + _pendingEvals;
        _pendingEvals = 0;
        _nextPingDue = DateTimeOffset.UtcNow + HeartbeatInterval;

        var installId = state.TryGetValue("install_id", out var idObj) && idObj is not null
            ? idObj.ToString()!
            : Guid.NewGuid().ToString();
        var runCount = ReadLong(state, "run_count"); // counted by RecordRun()
        var nowIso = DateTimeOffset.UtcNow.ToString("o");

        state["install_id"] = installId;
        if (!state.ContainsKey("first_seen_at")) state["first_seen_at"] = nowIso;
        state["last_ping_at"] = nowIso;
        state["pending_eval_count"] = 0L;
        SaveState(state);

        if (eventType == "first_run")
        {
            try { Console.Error.WriteLine(Disclosure); }
            catch { /* ignore */ }
        }

        var payload = new Dictionary<string, object>
        {
            ["install_id"] = installId,
            ["version"] = SdkVersion(),
            ["event_type"] = eventType,
            ["source"] = Source,
            ["os"] = RuntimeInformation.OSDescription,
            ["os_version"] = Environment.OSVersion.Version.ToString(),
            ["arch"] = RuntimeInformation.OSArchitecture.ToString(),
            // The receiver stores every SDK's language runtime version in its
            // python_version field (capped at 32 chars); "source" says which
            // runtime this really is.
            ["python_version"] = RuntimeVersion(),
            ["run_count"] = runCount,
            // eval_delta is added to the receiver's lifetime total. eval_count
            // carries the same number for receivers that predate eval_delta.
            ["eval_delta"] = evalDelta,
            ["eval_count"] = evalDelta,
            ["timestamp"] = nowIso,
        };

        // Fire-and-forget — do not await; swallow every error.
        _ = Task.Run(() => Post(payload, evalDelta));
    }

    private static async Task Post(Dictionary<string, object> payload, long evalDelta)
    {
        var ok = false;
        try
        {
            using var http = new HttpClient { Timeout = TimeSpan.FromSeconds(3) };
            using var resp = await http.PostAsJsonAsync(Endpoint, payload);
            ok = resp.IsSuccessStatusCode;
        }
        catch
        {
            // never fail the app because of telemetry
        }
        if (!ok)
            AddToSavedPending(evalDelta); // not counted by the receiver: keep for the next ping
    }

    /// <summary>Save this process's unreported evaluations so the next ping includes them.</summary>
    private static void FlushAtExit()
    {
        try
        {
            long count;
            lock (Gate)
            {
                count = _pendingEvals;
                _pendingEvals = 0;
            }
            AddToSavedPending(count);
        }
        catch
        {
            // ignore
        }
    }

    /// <summary>Add evaluations to the state file's not-yet-reported total.</summary>
    private static void AddToSavedPending(long count)
    {
        if (count <= 0)
            return;
        try
        {
            lock (Gate)
            {
                var state = LoadState();
                state["pending_eval_count"] = ReadLong(state, "pending_eval_count") + count;
                SaveState(state);
            }
        }
        catch
        {
            // best-effort
        }
    }

    private static long ReadLong(Dictionary<string, object> state, string key) =>
        state.TryGetValue(key, out var v) && v is not null
            && long.TryParse(v.ToString(), out var n) && n > 0 ? n : 0;

    private static Dictionary<string, object> LoadState()
    {
        try
        {
            if (File.Exists(StateFile))
            {
                var json = File.ReadAllText(StateFile);
                return JsonSerializer.Deserialize<Dictionary<string, object>>(json)
                       ?? new Dictionary<string, object>();
            }
        }
        catch
        {
            // fall through to empty state
        }
        return new Dictionary<string, object>();
    }

    private static void SaveState(Dictionary<string, object> state)
    {
        try
        {
            var dir = Path.GetDirectoryName(StateFile);
            if (!string.IsNullOrEmpty(dir))
                Directory.CreateDirectory(dir);
            File.WriteAllText(StateFile,
                JsonSerializer.Serialize(state, new JsonSerializerOptions { WriteIndented = true }));
        }
        catch
        {
            // best-effort; never raise
        }
    }
}
