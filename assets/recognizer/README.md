# Where the embedded assets come from

`scripts/repo_rules.py` compares these tables with the files. Empty cells were not recorded.

## glyphs

The five digits in a glyph's file name are the second it was cut from.

| Seconds | Files | Broadcast | Source |
|---|---|---|---|
| 02650-03135 | 90 | | |
| 14785-19144 | 102 | | |

## digits_lr.bin

`vision/tools/train_digits.py` rebuilds it from the archive it pins.

## strip_templates.json

The anchor is rows 1-12, columns 18-65 of the autocontrasted 26 Sep 2026 frame at second 14790.

Each map template is the per-pixel median of the 12x50 window after the anchor, over frames where the
score read 0-0 and the anchor matched at 0.75 or more. Confirm the map from the strip and the series'
order first. The scripts for these and the pause templates were not kept.

| Map | Frames | Broadcast | Source |
|---|---|---|---|
| Abyss, Ascent, Lotus | | 26 Sep 2026, live capture | |
| Summit | 72 | 16 Oct 2026, VIT vs LOUD, map 2 | twitch.tv/valorant VOD 2902056335, 7251-7322 s |
| Haven | | 16 Oct 2026, VIT vs LOUD, map 3 | same VOD |
| Split | 108 | 8 Oct 2026, VIT vs NS, map 1 | twitch.tv/valorant VOD 2895001673, 10290-10620 s |
| Sunset | 79 | 10 Oct 2026, NRG vs LOUD, map 2 | twitch.tv/valorant VOD 2896799484, 5676-6006 s |
| Breeze | 65 | 22 Aug 2026, BESTIA vs G2, map 1 | twitch.tv/valorant_americas VOD 2853632850, 2032-2412 s (720p60) |
| Bind | 112 | 11 May 2026, LOUD vs LEVIATÁN, map 1 | youtube.com/watch?v=HL6dGXZ9-tc, 360-478 s |
| Corrode | 68 | 15 Mar 2026, NS vs PRX, map 1 | youtube.com/watch?v=NR1AEXusjac, 474-552 s |
| Pearl | 62 | 8 Jun 2026, VIT vs FUT, map 1 | youtube.com/watch?v=pL4dzDvZkLs, 135-210 s |
| Fracture | 74 | 21 Jun 2026, PRX vs LEV, map 1 | youtube.com/watch?v=yWqPVOvSJPg, 126-231 s |
| Icebox | 89 | 31 Aug 2025, SEN vs NRG, map 2 | youtube.com/watch?v=VdsIJnK_kss, 22-110 s |

Icebox is from the 2025 HUD. The classifier cannot read its plates, so 0-0 was confirmed from the round
timer.

## pause_templates.json

Each phrase is binarized from one frame.

| Phrase | Region | Broadcast | Source |
|---|---|---|---|
| `HALFTIME` | header | 26 Sep 2026 | test frame `halftime-6000.jpg` |
| `HALFTIME` | card | | |
| `TECH PAUSE` | header | 29 Sep 2026, Champions Shanghai | |
| `TIMEOUT` | header | Champions Shanghai, `TIMEOUT - TEAM VITALITY` | test frame `timeout-8385.jpg` |
