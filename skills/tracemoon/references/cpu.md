# CPU and Skynet

For an authorized PID, capture once with an explicit duration. Replace placeholders with verified values.

```sh
tracemoon record --format json -p "$PID" -d 5 -o "$DIR/cpu.tprof" --timeline
tracemoon report "$DIR/cpu.tprof" --format json --top 10
tracemoon callers "$DIR/cpu.tprof" --format json --source "$SOURCE" --line "$LINE"
tracemoon callees "$DIR/cpu.tprof" --format json --source "$SOURCE" --line "$LINE"
tracemoon analyze "$DIR/cpu.tprof" --format json
tracemoon timeline "$DIR/cpu.tprof" --format json --limit 3
tracemoon diff "$BEFORE" "$AFTER" --format json
```

For a single snapshot, use `dump -p "$PID" --format json`. For a short ranking without a file use `top -d 3 -p "$PID" --format json`. On Linux, authorized spawn mode replaces `-p "$PID"` with `-- lua script.lua` at the end.

- Match Skynet with repeated `--service` selectors. Each is an exact label or a handle like `:0000000a`. Prefer a handle within one run and a stable registered name across runs. Native worker stacks cannot be assigned to an individual service.
- Inspect `metadata.ticks`, `failed_ticks`, `effective_hz`, `layout_confirmed` and `selected_stacks`. One tick can produce many stacks. Own counts leaf observations. Inclusive counts each distinct location once per stack.
- Use the returned `frame.source` and `frame.line` for neighbors. Open the matching local file only within the intended source tree. Check the revision and `function_start_line` / `function_end_line` before attributing a hot line to a function. Unnamed Lua closures are expected.
- Compare equivalent workloads and observation windows. Timeline gaps break consecutive runs. Repeated stacks can reflect loops, separate requests, blocking or suspended coroutines. Never infer message latency or CPU seconds from these counts.
