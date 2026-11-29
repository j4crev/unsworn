-- Used by run.py: sends BENCH_METHOD with the body in BENCH_BODY_FILE, if
-- set, and prints the results as one JSON line.
-- If BENCH_UNIQUE_ID_TOKEN is set, each request replaces that token in the
-- body with a unique per-thread monotonic integer string (for at-most-once
-- transactional write benchmarks such as [dimedb]).
-- If BENCH_ACCOUNTS >= 2 and BENCH_FROM_TOKEN / BENCH_TO_TOKEN are set, each
-- request also picks two distinct accounts in 1..BENCH_ACCOUNTS (for transfer
-- benchmarks debiting one account and crediting another). BENCH_CONTENTION
-- (0..100) sets the percentage of requests directed at the hot pair (1 <-> 2).
local method = os.getenv("BENCH_METHOD")
local body_file = os.getenv("BENCH_BODY_FILE")
local unique_token = os.getenv("BENCH_UNIQUE_ID_TOKEN")
local from_token = os.getenv("BENCH_FROM_TOKEN")
local to_token = os.getenv("BENCH_TO_TOKEN")
local accounts_n = tonumber(os.getenv("BENCH_ACCOUNTS") or "0") or 0
local contention_pct = tonumber(os.getenv("BENCH_CONTENTION") or "0") or 0
local body_template = nil

if method then wrk.method = method end
if body_file and body_file ~= "" then
  local f = assert(io.open(body_file, "rb"))
  local content = f:read("*a")
  f:close()
  if unique_token and unique_token ~= "" then
    body_template = content
  else
    wrk.body = content
  end
end

local thread_counter = 0
function setup(thread)
  thread_counter = thread_counter + 1
  thread:set("tid", thread_counter)
end

local req_seq = 0
local id_prefix = 0
local rng = 0
local id_base = tonumber(os.getenv("BENCH_ID_BASE") or "0") or 0
function init(args)
  -- Offset by run base (or wall clock) + thread id so warmup, measured runs,
  -- and back-to-back scenarios never reuse request_ids.
  local base = id_base > 0 and id_base or ((os.time() % 1000000) * 1000000000)
  id_prefix = base + tid * 10000000
  rng = (os.time() + tid * 2654435761) % 4294967296
end

if unique_token and unique_token ~= "" then
  local pick_accounts = accounts_n >= 2 and from_token and from_token ~= "" and to_token and to_token ~= ""
  function request()
    req_seq = req_seq + 1
    local body = string.gsub(body_template, unique_token, tostring(id_prefix + req_seq))
    if pick_accounts then
      rng = (rng * 1664525 + 1013904223) % 4294967296
      local pool = accounts_n
      if contention_pct > 0 and (rng % 100) < contention_pct then
        pool = 2
      end
      rng = (rng * 1664525 + 1013904223) % 4294967296
      local from_id = (rng % pool) + 1
      rng = (rng * 1664525 + 1013904223) % 4294967296
      local to_id = ((from_id - 1 + 1 + (rng % (pool - 1))) % pool) + 1
      body = string.gsub(body, from_token, tostring(from_id))
      body = string.gsub(body, to_token, tostring(to_id))
    end
    return wrk.format(nil, nil, nil, body)
  end
end

function done(summary, latency, requests)
  local e = summary.errors
  io.write(string.format(
    '\nBENCH_JSON {"requests":%d,"duration_us":%d,"bytes":%d,"non2xx":%d,' ..
    '"errors":%d,"p50_us":%d,"p90_us":%d,"p99_us":%d,"p999_us":%d,"max_us":%d,"mean_us":%.1f}\n',
    summary.requests, summary.duration, summary.bytes, e.status,
    e.connect + e.read + e.write + e.timeout,
    latency:percentile(50), latency:percentile(90), latency:percentile(99),
    latency:percentile(99.9), latency.max, latency.mean))
end
