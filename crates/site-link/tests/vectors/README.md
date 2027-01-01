The zone-link spec's conformance vectors (`frames`, `codes`, `proof`, `zone_facts`), copied unchanged from
subspace-extensions `conformance/vectors/zone-link/` at commit
99cdabe80ea9916682b91c4ff8f291d2db5e139b (zone-link 0.2.1). The `answer` and feature vectors are the zone's
side and are not used here. Copy them again when the spec's version changes.

`arena_frames.json` holds the `parse_frame` cases of `arenas.json` and then of `bots.json` (zone-link
0.6.0: the `arena_event` frame with `record` and `changed` events, whose `what` is open since 0.6.0,
and `ready` with `arena_after` and `arena_changes`), each case copied unchanged, from
subspace-extensions commit a0d76091045fdec19231ed37a5bf845229f727ca (zone-link 0.6.0 on main), and
then the `parse_frame` cases of `comods.json` (zone-link 0.10.0: a record's `comods`), each copied
unchanged, from commit 52ed6ca34f6915429f1998c47576d661ed26ceda (zone-link 0.11.0 on main). The rest of
`arenas.json`, `bots.json` and `comods.json` is the zone's side (`answer`), and `arenas.json` is over
a megabyte, so it is not copied.

`my_rights.json` holds the `rights` cases and then the `my_rights` `answer` cases of
`staff-levels.json` (zone-link 0.28.1: the results of `my_rights`), each copied unchanged, from
subspace-extensions commit 717d0ca979e1033f5afe1c299546279508869ac0. The site reads their results
with `rights::parse` and relays the `answer` cases' frames; the rest of `staff-levels.json` is the
zone's side and is several megabytes, so it is not copied.

`my_rights_staff.json` holds the `rights` cases and then the `my_rights` `answer` case of
`my-rights-staff.json` (zone-link 0.34.0: each arena entry's `staff`), each copied unchanged, from
subspace-extensions commit efbe2e0b6034a6a67b2e1d9129ba67dded122ad5. Its `may` cases are the
zone's side and are not copied.

`join.json` is subspace-extensions `conformance/vectors/zone-link/join.json` (zone-link 0.7.0: the
`join_link` cases, a site's link into an arena from `zone_info`'s `play_url`), copied unchanged from
commit e34914ddd0105dba22eeba4d9d371a0dcbfe0953.
