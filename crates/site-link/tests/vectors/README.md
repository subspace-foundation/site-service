The zone-link spec's conformance vectors (`frames`, `codes`, `proof`, `zone_facts`), copied unchanged from
subspace-extensions `conformance/vectors/zone-link/` at commit
99cdabe80ea9916682b91c4ff8f291d2db5e139b (zone-link 0.2.1). The `answer` and feature vectors are the zone's
side and are not used here. Copy them again when the spec's version changes.

`arena_frames.json` holds the `parse_frame` cases of `arenas.json` (zone-link 0.4.0: the
`arena_event` frame with `record` and `changed` events, and `ready` with `arena_after` and
`arena_changes`), each case copied unchanged, from subspace-extensions commit
0fbc7fdfb886bc908c3c2846fc7f7fb73038bbae (zone-link 0.4.0 on main). The rest of `arenas.json` is the zone's side (`answer`) and over a megabyte, so it is
not copied.
