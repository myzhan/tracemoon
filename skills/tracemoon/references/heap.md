# Heap ownership

Live capture requires Linux and a verified Lua 5.4, 5.5.0 or 5.5.1 ABI. Check `doctor` for `heap_version_note`. When automatic detection lacks the patch level, use the verified target version with `--lua-version 5.5.0` or `--lua-version 5.5.1` on capture or core queries. Compare only snapshots with matching `lua_abi`. A short budget still pauses every target thread. Cleanup may exceed the budget. For authorized capture use a fresh path.

```sh
tracemoon mem capture --format json -p "$PID" --max-pause-ms 500 -o "$SNAP"
tracemoon mem report "$SNAP" --format json --limit 5
tracemoon mem objects "$SNAP" --format json --type table --min-bytes 4096
tracemoon mem search "$SNAP" --format json --key sessions
tracemoon mem refs "$SNAP" --format json --object "$ADDR" --direction incoming
tracemoon mem paths "$SNAP" --format json --object "$ADDR" --max-paths 3
tracemoon mem inspect "$SNAP" --format json --object "$ADDR"
tracemoon mem analyze "$SNAP" --format json
tracemoon mem diff "$BEFORE" "$AFTER" --format json
```

For Linux ELF64 cores use `mem report "$CORE" --exe "$MATCHING_ELF" --format json` and repeat the core and executable arguments for further queries. Skynet requires the matching binary with symbol H. Missing pages can leave a partial graph. Avoid forcing a guessed Lua version.

A key match identifies the owner table in `address`. Follow `value_object` when available. Null can indicate a scalar or incomplete capture. Search sees captured edge labels and bounded previews, so a miss is inconclusive. Select the same service for subsequent queries. Use only addresses from the same snapshot.

Separate shallow private bytes, deduplicated shared bytes and reachable bytes. Reachable subgraphs overlap. Weak, conditional and unknown edges do not establish strong ownership. Unconfirmed reachability does not prove garbage. A holding function can suggest a code location but cannot prove an allocation site. Check persistent growth across comparable snapshots before raising a leak hypothesis.
