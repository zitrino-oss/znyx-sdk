# frozen_string_literal: true

require "net/http"
require "uri"
require "json"
require "securerandom"
require "rbconfig"
require "time"
require "fileutils"

module ZnyxSdk
  # Anonymous install telemetry for the ZNYX Ruby SDK.
  #
  # Sends a single fire-and-forget ping when a client is first constructed, then
  # at most one "heartbeat" ping per 24h. Non-sensitive metadata only:
  # install_id (random UUID, persisted to ~/.znyx/sdk-state-ruby.json), SDK
  # version, source ("ruby-sdk"), OS / arch / Ruby version, run_count (processes
  # that created a client: counted once per process, even when no ping is due),
  # and eval_delta: how many evaluate calls succeeded since the previous ping (a
  # number only, never content). Calls not yet reported are kept in the state
  # file across process exits and sent with the next ping. The state file is per
  # language, so this SDK's ping schedule is independent of any other ZNYX SDK
  # installed on the same machine.
  #
  # No PII, no request content, no tenant data. Opt out with
  # ZNYX_TELEMETRY=false (on by default). Disclosed once to stderr on the first
  # run. Every operation is best-effort — telemetry must never slow down, block,
  # or break the calling application. See TELEMETRY.md.
  module Telemetry
    # Telemetry endpoint. Defaults to the ZNYX production receiver so anonymous
    # install telemetry is on out of the box (opt-out, fully transparent).
    # Override with ZNYX_TELEMETRY_URL (or ZNYX_HEARTBEAT_URL), or opt out with
    # ZNYX_TELEMETRY=false.
    #
    # Defaults to the ZNYX receiver. An EMPTY value removes the destination, which is
    # distinct from leaving it unset: with no destination nothing is sent even though this
    # SDK is opt-out, giving an air-gapped deployment a verifiable guarantee. Hence the
    # nil? checks rather than empty? — the latter would collapse "" back into the default.
    ENDPOINT = if !ENV["ZNYX_TELEMETRY_URL"].nil?
                 ENV["ZNYX_TELEMETRY_URL"].strip
               elsif !ENV["ZNYX_HEARTBEAT_URL"].nil?
                 ENV["ZNYX_HEARTBEAT_URL"].strip
               else
                 "https://cp.znyx.ai/v1/install-telemetry"
               end

    STATE_FILE = File.join(Dir.home, ".znyx", "sdk-state-ruby.json")
    HEARTBEAT_INTERVAL = 86_400 # seconds (24h)
    SOURCE = "ruby-sdk"

    DISCLOSURE =
      "[znyx-sdk] Anonymous usage telemetry is on (install id, SDK version, OS - " \
      "no PII, no request content). Opt out with ZNYX_TELEMETRY=false."

    # Guards @pending_evals, @next_ping_due and every state-file read-modify-write.
    # Reentrant calls never happen: post runs on its own thread.
    LOCK = Mutex.new

    @attempted = false
    @active = false
    # Evaluations counted in this process and not yet written to the state file.
    @pending_evals = 0
    # Monotonic time at which the next heartbeat is due; nil until the first check.
    @next_ping_due = nil

    class << self
      # Send an anonymous install ping, throttled to once per 24h. Fire-and-forget.
      def maybe_send_install_ping
        return if @attempted

        @attempted = true

        return if ENDPOINT.to_s.empty? || !enabled?

        @active = true
        at_exit { flush_at_exit }
        LOCK.synchronize do
          record_run
          ping_if_due
        end
      rescue StandardError
        # Telemetry must never break client construction.
      end

      # Count one successful evaluate call. Cheap: an in-memory increment, plus a
      # heartbeat when one is due, so a long-running process still reports daily.
      def record_evaluation
        return unless @active

        LOCK.synchronize do
          @pending_evals += 1
          ping_if_due if @next_ping_due && monotonic_now >= @next_ping_due
        end
      rescue StandardError
        # Telemetry must never break an evaluate call.
      end

      private

      # Count this process as one run, whether or not a ping goes out now. Runs
      # used to be counted only when a ping was sent (at most once a day), so the
      # reported run_count undercounted every install that ran more often.
      # Caller holds LOCK.
      def record_run
        state = load_state
        state["run_count"] = read_count(state, "run_count") + 1
        save_state(state)
      end

      # Caller holds LOCK.
      def ping_if_due
        state = load_state
        last_ping = state["last_ping_at"]

        if last_ping.nil?
          event_type = "first_run"
        else
          begin
            elapsed = Time.now - Time.iso8601(last_ping)
          rescue StandardError
            elapsed = HEARTBEAT_INTERVAL # unparseable -> treat as due
          end
          if elapsed < HEARTBEAT_INTERVAL
            @next_ping_due = monotonic_now + (HEARTBEAT_INTERVAL - [elapsed, 0].max)
            return # throttled
          end

          event_type = "heartbeat"
        end

        # Everything not yet reported: earlier processes' (from the state file)
        # plus this process's. Cleared now; post puts it back if the send fails.
        eval_delta = read_count(state, "pending_eval_count") + @pending_evals
        @pending_evals = 0
        @next_ping_due = monotonic_now + HEARTBEAT_INTERVAL

        install_id = state["install_id"] || SecureRandom.uuid
        run_count  = read_count(state, "run_count") # counted by record_run
        now_iso    = Time.now.utc.iso8601

        state.merge!(
          "install_id"         => install_id,
          "first_seen_at"      => state["first_seen_at"] || now_iso,
          "last_ping_at"       => now_iso,
          "pending_eval_count" => 0
        )
        save_state(state)

        if event_type == "first_run"
          begin
            warn DISCLOSURE
          rescue StandardError
            # ignore
          end
        end

        payload = {
          install_id:     install_id,
          version:        version,
          event_type:     event_type,
          source:         SOURCE,
          os:             RbConfig::CONFIG["host_os"],
          os_version:     host_os_version,
          arch:           RbConfig::CONFIG["host_cpu"],
          # The receiver stores every SDK's language runtime version in its
          # python_version field; "source" says which runtime this really is.
          python_version: RUBY_VERSION,
          run_count:      run_count,
          # eval_delta is added to the receiver's lifetime total. eval_count
          # carries the same number for receivers that predate eval_delta.
          eval_delta:     eval_delta,
          eval_count:     eval_delta,
          timestamp:      now_iso
        }

        Thread.new { post(payload, eval_delta) }
      end

      # Save this process's unreported evaluations so the next ping includes them.
      def flush_at_exit
        count = LOCK.synchronize do
          n = @pending_evals
          @pending_evals = 0
          n
        end
        add_to_saved_pending(count)
      rescue StandardError
        # ignore
      end

      # Add evaluations to the state file's not-yet-reported total.
      def add_to_saved_pending(count)
        return if count <= 0

        LOCK.synchronize do
          state = load_state
          state["pending_eval_count"] = read_count(state, "pending_eval_count") + count
          save_state(state)
        end
      rescue StandardError
        # best-effort
      end

      def read_count(state, key)
        n = Integer(state[key] || 0)
        n.positive? ? n : 0
      rescue StandardError
        0
      end

      def monotonic_now
        Process.clock_gettime(Process::CLOCK_MONOTONIC)
      end

      def enabled?
        val = (ENV["ZNYX_TELEMETRY"] || ENV["GUARDRAILS_TELEMETRY"] || "true").downcase
        !%w[false 0 no].include?(val)
      end

      def version
        defined?(ZnyxSdk::VERSION) ? ZnyxSdk::VERSION : "unknown"
      end

      def host_os_version
        `uname -r`.strip
      rescue StandardError
        "unknown"
      end

      def load_state
        return {} unless File.exist?(STATE_FILE)

        JSON.parse(File.read(STATE_FILE))
      rescue StandardError
        {}
      end

      def save_state(state)
        FileUtils.mkdir_p(File.dirname(STATE_FILE))
        File.write(STATE_FILE, JSON.pretty_generate(state))
      rescue StandardError
        # best-effort; never raise
      end

      def post(payload, eval_delta)
        ok = false
        begin
          uri = URI.parse(ENDPOINT)
          http = Net::HTTP.new(uri.host, uri.port)
          http.use_ssl = uri.scheme == "https"
          http.open_timeout = 3
          http.read_timeout = 3

          request = Net::HTTP::Post.new(uri.request_uri)
          request["Content-Type"] = "application/json"
          request.body = JSON.generate(payload)

          ok = http.request(request).code.to_i < 400
        rescue StandardError
          # never fail the app because of telemetry
        end
        # Not counted by the receiver: keep them for the next ping.
        add_to_saved_pending(eval_delta) unless ok
      end
    end
  end
end
