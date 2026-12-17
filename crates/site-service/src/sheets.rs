//! What an Armory file is, from its bytes: a map, a tileset, a graphic the size of a stock sheet,
//! a banner, a map object or a level file. The kind the request names must be the kind the bytes are; a good file of
//! another kind is refused with what it is ("This is a tileset, not a map.").
//!
//! - **map**: a `.lvl`, as for owner uploads: an optional `BM` tileset, then whole tiles.
//! - **lvz**: a `.lvz`, checked as for owner uploads.
//! - **tileset**: a 304×160, 8-bit BMP.
//! - **banner**: a 12×8, 8-bit BMP.
//! - **graphic**: a BMP or PNG exactly the size of one of the stock sheets in [`SHEETS`]. Where
//!   sheets share a size, the request names which (`sheet`).
//! - **mapobject**: a BMP or PNG of any size up to [`MAP_OBJECT_SIDE`] on each side, at most
//!   1 MiB: an image a zone places on a map (an LVZ image). Only asked for by name: an image that
//!   fits a stock sheet is still a map object when the request says so.
//!
//! Only the headers are read: nothing is decoded. A browser draws previews itself, and a zone or
//! client that uses a file checks it again.

use site_accounts::armory::Kind;

/// A stock sheet a graphic can stand in for: its name, its size in pixels and its frame size
/// (the frames fill the sheet in a grid).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sheet {
    /// The sheet's name: its stock file name without the extension.
    pub name: &'static str,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Width of one frame.
    pub frame_width: u32,
    /// Height of one frame.
    pub frame_height: u32,
}

const fn s(name: &'static str, width: u32, height: u32, fw: u32, fh: u32) -> Sheet {
    Sheet {
        name,
        width,
        height,
        frame_width: fw,
        frame_height: fh,
    }
}

/// The stock sheets, at their stock sizes.
pub const SHEETS: &[Sheet] = &[
    s("ships", 360, 1152, 36, 36),
    s("ship1", 360, 144, 36, 36),
    s("ship2", 360, 144, 36, 36),
    s("ship3", 360, 144, 36, 36),
    s("ship4", 360, 144, 36, 36),
    s("ship5", 360, 144, 36, 36),
    s("ship6", 360, 144, 36, 36),
    s("ship7", 360, 144, 36, 36),
    s("ship8", 360, 144, 36, 36),
    s("bullets", 20, 50, 5, 5),
    s("bombs", 160, 208, 16, 16),
    s("mines", 160, 128, 16, 16),
    s("shrapnel", 80, 48, 8, 8),
    s("prizes", 160, 16, 16, 16),
    s("explode0", 112, 16, 16, 16),
    s("explode1", 288, 288, 48, 48),
    s("explode2", 320, 880, 80, 80),
    s("empburst", 400, 160, 80, 80),
    s("warp", 288, 144, 48, 48),
    s("exhaust", 304, 32, 16, 16),
    s("trail", 160, 80, 16, 16),
    s("rocket", 312, 48, 24, 24),
    s("repel", 480, 192, 96, 96),
    s("shield", 160, 16, 16, 16),
    s("super", 160, 16, 16, 16),
    s("powerb", 160, 48, 16, 16),
    s("goal", 144, 32, 16, 16),
    s("flag", 160, 32, 16, 16),
    s("warppnt", 160, 16, 16, 16),
    s("wall", 160, 32, 16, 16),
    s("over1", 240, 32, 16, 16),
    s("over2", 320, 96, 32, 32),
    s("over3", 240, 32, 16, 16),
    s("over4", 480, 192, 96, 96),
    s("over5", 320, 480, 80, 80),
    s("gradient", 14, 8, 14, 8),
    // The screen and HUD sheets.
    s("engyfont", 160, 24, 16, 24),
    s("hlthbar", 232, 28, 116, 28),
    s("icons", 234, 144, 26, 24),
    s("icondoor", 132, 26, 11, 13),
    s("tallfont", 384, 192, 8, 12),
    s("colors", 128, 40, 128, 40),
];

/// A tileset's size: 19×10 tiles of 16 pixels.
pub const TILESET: (u32, u32) = (304, 160);
/// A banner's size.
pub const BANNER: (u32, u32) = (12, 8);
/// The longest side a map object may have.
pub const MAP_OBJECT_SIDE: u32 = 1024;

/// The most a file of this kind may be.
pub fn max(kind: Kind) -> usize {
    match kind {
        Kind::Map | Kind::Graphic => 2 * 1024 * 1024,
        Kind::Tileset => 64 * 1024,
        // A 12×8, 8-bit BMP with a full 256-colour palette is 1,174 bytes.
        Kind::Banner => 2 * 1024,
        Kind::MapObject => 1024 * 1024,
        Kind::Mode => 0,
        Kind::Lvz => crate::uploads::FILE_MAX,
    }
}

/// The largest file of any kind: the body limit of the upload route.
pub const FILE_MAX: usize = crate::uploads::FILE_MAX;

/// A file that passed [`check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checked {
    /// The extension it is kept under: `lvl`, `bmp` or `png`.
    pub extension: &'static str,
    /// For a graphic, the stock sheet it stands in for.
    pub sheet: Option<&'static str>,
}

/// Why a file is refused: an API error code and a message for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// `invalid_file`, `wrong_kind` or `which_sheet`.
    pub code: &'static str,
    /// What is wrong, in a sentence.
    pub message: String,
}

fn refuse(code: &'static str, message: impl Into<String>) -> Refused {
    Refused {
        code,
        message: message.into(),
    }
}

/// An image's header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Image {
    width: u32,
    height: u32,
    /// Bits per pixel (a BMP's; 0 for a PNG).
    bits: u16,
    png: bool,
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// What the bytes are, before the kind is compared.
enum Found {
    Map,
    Image(Image),
}

const SIDE_MAX: u32 = 4096;

fn read_bmp(b: &[u8]) -> Result<Image, Refused> {
    const BAD: &str = "This BMP's header is broken.";
    let (Some(offset), Some(dib), Some(w), Some(h), Some(planes), Some(bits), Some(comp)) = (
        le32(b, 10),
        le32(b, 14),
        le32(b, 18),
        le32(b, 22),
        le16(b, 26),
        le16(b, 28),
        le32(b, 30),
    ) else {
        return Err(refuse("invalid_file", BAD));
    };
    let (w, h) = (w as i32, (h as i32).unsigned_abs());
    if dib < 40
        || planes != 1
        || !matches!(bits, 1 | 4 | 8 | 16 | 24 | 32)
        || comp > 3
        || offset as usize >= b.len()
        || w <= 0
        || w as u32 > SIDE_MAX
        || h == 0
        || h > SIDE_MAX
    {
        return Err(refuse("invalid_file", BAD));
    }
    Ok(Image {
        width: w as u32,
        height: h,
        bits,
        png: false,
    })
}

fn read_png(b: &[u8]) -> Result<Image, Refused> {
    const BAD: &str = "This PNG's header is broken.";
    if be32(b, 8) != Some(13) || b.get(12..16) != Some(b"IHDR") {
        return Err(refuse("invalid_file", BAD));
    }
    let (Some(w), Some(h)) = (be32(b, 16), be32(b, 20)) else {
        return Err(refuse("invalid_file", BAD));
    };
    if !(1..=SIDE_MAX).contains(&w) || !(1..=SIDE_MAX).contains(&h) {
        return Err(refuse("invalid_file", BAD));
    }
    Ok(Image {
        width: w,
        height: h,
        bits: 0,
        png: true,
    })
}

fn found(b: &[u8]) -> Result<Found, Refused> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return read_png(b).map(Found::Image);
    }
    if b.starts_with(b"BM") {
        let len = le32(b, 2).unwrap_or(0) as usize;
        // A BMP whose own length is shorter than the file is a map's tileset, with tiles after.
        if (14..b.len()).contains(&len) {
            return crate::uploads::check_map(b)
                .map(|()| Found::Map)
                .map_err(|why| refuse("invalid_file", why));
        }
        if len > b.len() {
            return Err(refuse("invalid_file", "This BMP is cut short."));
        }
        return read_bmp(b).map(Found::Image);
    }
    crate::uploads::check_map(b)
        .map(|()| Found::Map)
        .map_err(|_| {
            refuse(
                "invalid_file",
                "This is not a map, a tileset, a graphic, a banner, a map object or a level file.",
            )
        })
}

/// The stock sheets `width` × `height` fits.
pub fn sheets_of(width: u32, height: u32) -> Vec<&'static Sheet> {
    SHEETS
        .iter()
        .filter(|s| (s.width, s.height) == (width, height))
        .collect()
}

/// What kind an image of this header is, if any.
fn kind_of(i: &Image) -> Option<Kind> {
    let size = (i.width, i.height);
    if !i.png && size == TILESET {
        Some(Kind::Tileset)
    } else if !i.png && size == BANNER {
        Some(Kind::Banner)
    } else if !sheets_of(i.width, i.height).is_empty() {
        Some(Kind::Graphic)
    } else {
        None
    }
}

fn a(kind: Kind) -> &'static str {
    match kind {
        Kind::Map => "a map",
        Kind::Tileset => "a tileset",
        Kind::Graphic => "a graphic",
        Kind::Banner => "a banner",
        Kind::MapObject => "a map object",
        Kind::Mode => "a game mode",
        Kind::Lvz => "a level file",
    }
}

/// Checks that `bytes` are a file of `want` (and, for a graphic, of `sheet` when given).
pub fn check(want: Kind, sheet: Option<&str>, bytes: &[u8]) -> Result<Checked, Refused> {
    if sheet.is_some() && want != Kind::Graphic {
        return Err(refuse("invalid_file", "Only a graphic names a sheet."));
    }
    if bytes.starts_with(b"CONT") {
        crate::uploads::check_lvz(bytes).map_err(|why| refuse("invalid_file", why))?;
        if want != Kind::Lvz {
            return Err(refuse(
                "wrong_kind",
                format!("This is a level file, not {}.", a(want)),
            ));
        }
        return Ok(Checked {
            extension: "lvz",
            sheet: None,
        });
    }
    let image = match found(bytes)? {
        Found::Map if want == Kind::Map => {
            return Ok(Checked {
                extension: "lvl",
                sheet: None,
            });
        }
        Found::Map => {
            return Err(refuse(
                "wrong_kind",
                format!("This is a map, not {}.", a(want)),
            ));
        }
        Found::Image(i) => i,
    };
    let (w, h) = (image.width, image.height);
    let extension = if image.png { "png" } else { "bmp" };
    if want == Kind::MapObject {
        if w > MAP_OBJECT_SIDE || h > MAP_OBJECT_SIDE {
            return Err(refuse(
                "invalid_file",
                format!(
                    "A map object is at most {MAP_OBJECT_SIDE}×{MAP_OBJECT_SIDE}; this image is {w}×{h}."
                ),
            ));
        }
        return Ok(Checked {
            extension,
            sheet: None,
        });
    }
    let is = kind_of(&image);
    if is != Some(want) {
        let msg = match (is, want) {
            (Some(is), _) => format!("This is {}, not {}.", a(is), a(want)),
            (None, Kind::Map) => "This is an image, not a map.".to_string(),
            (None, Kind::Tileset) if (w, h) == TILESET => {
                "A tileset is a BMP, not a PNG.".to_string()
            }
            (None, Kind::Tileset) => format!("A tileset is 304×160; this image is {w}×{h}."),
            (None, Kind::Banner) if (w, h) == BANNER => "A banner is a BMP, not a PNG.".to_string(),
            (None, Kind::Banner) => format!("A banner is 12×8; this image is {w}×{h}."),
            (None, _) => format!("This image is {w}×{h}, which is no stock sheet's size."),
        };
        return Err(refuse("wrong_kind", msg));
    }
    match want {
        Kind::Tileset | Kind::Banner if image.bits != 8 => Err(refuse(
            "invalid_file",
            format!(
                "{} is an 8-bit BMP; this one has {} bits per pixel.",
                capital(a(want)),
                image.bits
            ),
        )),
        Kind::Graphic => {
            let fits = sheets_of(w, h);
            let chosen = match sheet {
                Some(name) => fits.iter().find(|s| s.name == name).ok_or_else(|| {
                    match SHEETS.iter().find(|s| s.name == name) {
                        Some(s) => refuse(
                            "wrong_kind",
                            format!("This image is {w}×{h}; {name} is {}×{}.", s.width, s.height),
                        ),
                        None => refuse("invalid_file", format!("{name:?} is no stock sheet.")),
                    }
                })?,
                None if fits.len() == 1 => &fits[0],
                None => {
                    let names: Vec<&str> = fits.iter().map(|s| s.name).collect();
                    return Err(refuse(
                        "which_sheet",
                        format!(
                            "A {w}×{h} image fits {}: say which with ?sheet=.",
                            names.join(", ")
                        ),
                    ));
                }
            };
            Ok(Checked {
                extension,
                sheet: Some(chosen.name),
            })
        }
        _ => Ok(Checked {
            extension,
            sheet: None,
        }),
    }
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

/// Builders of minimal files, for tests here and in `tests/`.
#[cfg(test)]
pub(crate) mod make {
    /// A BMP header of `w`×`h` at `bits` per pixel, with zeroed pixels after.
    pub fn bmp(w: u32, h: u32, bits: u16) -> Vec<u8> {
        let row = ((w * u32::from(bits)).div_ceil(32) * 4) as usize;
        let palette = if bits <= 8 { 4usize << bits } else { 0 };
        let offset = 14 + 40 + palette;
        let len = offset + row * h as usize;
        let mut b = Vec::with_capacity(len);
        b.extend_from_slice(b"BM");
        b.extend_from_slice(&(len as u32).to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&(offset as u32).to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&w.to_le_bytes());
        b.extend_from_slice(&h.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&bits.to_le_bytes());
        b.resize(len, 0);
        b
    }

    /// A PNG signature and header of `w`×`h` (no image data: only the header is read).
    pub fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
        b.extend_from_slice(&13u32.to_be_bytes());
        b.extend_from_slice(b"IHDR");
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        b
    }

    /// A map of one tile, after `tileset` if given.
    pub fn map(tileset: Option<Vec<u8>>) -> Vec<u8> {
        let mut b = tileset.unwrap_or_default();
        b.extend_from_slice(&(10u32 | (20 << 12) | (1 << 24)).to_le_bytes());
        b
    }
}

#[cfg(test)]
mod tests {
    use super::make::*;
    use super::*;

    fn code(r: Result<Checked, Refused>) -> (&'static str, String) {
        let e = r.expect_err("refused");
        (e.code, e.message)
    }

    #[test]
    fn each_kind_passes_its_own_check() {
        let ok = |k, b: &[u8]| check(k, None, b).expect("accepted");
        assert_eq!(ok(Kind::Map, &map(None)).extension, "lvl");
        assert_eq!(ok(Kind::Map, &map(Some(bmp(304, 160, 8)))).extension, "lvl");
        assert_eq!(ok(Kind::Tileset, &bmp(304, 160, 8)).extension, "bmp");
        assert_eq!(ok(Kind::Banner, &bmp(12, 8, 8)).extension, "bmp");
        let g = ok(Kind::Graphic, &png(160, 208));
        assert_eq!((g.extension, g.sheet), ("png", Some("bombs")));
        let g = ok(Kind::Graphic, &bmp(360, 1152, 8));
        assert_eq!((g.extension, g.sheet), ("bmp", Some("ships")));
        assert!(max(Kind::Banner) < max(Kind::Tileset) && max(Kind::Tileset) < max(Kind::Map));
        assert!(bmp(304, 160, 8).len() <= max(Kind::Tileset));
        assert!(bmp(12, 8, 8).len() <= max(Kind::Banner));
    }

    #[test]
    fn a_map_object_is_any_image_up_to_1024_on_a_side() {
        let ok = |b: &[u8]| check(Kind::MapObject, None, b).expect("accepted");
        assert_eq!(ok(&png(48, 48)).extension, "png");
        assert_eq!(ok(&png(1024, 1024)).extension, "png");
        assert_eq!(ok(&bmp(37, 5, 24)).extension, "bmp");
        // An image the size of a stock sheet is a map object when the request says so.
        assert_eq!(ok(&png(160, 208)).sheet, None);
        assert_eq!(
            code(check(Kind::MapObject, None, &png(1025, 16))),
            (
                "invalid_file",
                "A map object is at most 1024×1024; this image is 1025×16.".into()
            )
        );
        assert_eq!(
            code(check(Kind::MapObject, None, &map(None))).1,
            "This is a map, not a map object."
        );
        assert_eq!(
            code(check(Kind::MapObject, Some("bombs"), &png(160, 208))).1,
            "Only a graphic names a sheet."
        );
        assert_eq!(max(Kind::MapObject), 1024 * 1024);
        // An image a map object may be is not taken for one when another kind is asked for.
        assert_eq!(
            code(check(Kind::Graphic, None, &png(48, 48))).0,
            "wrong_kind"
        );
    }

    #[test]
    fn a_good_file_of_another_kind_is_refused_with_what_it_is() {
        let cases: &[(Kind, Vec<u8>, &str)] = &[
            (Kind::Map, bmp(304, 160, 8), "This is a tileset, not a map."),
            (Kind::Map, bmp(12, 8, 8), "This is a banner, not a map."),
            (Kind::Map, png(160, 208), "This is a graphic, not a map."),
            (Kind::Map, png(99, 99), "This is an image, not a map."),
            (Kind::Tileset, map(None), "This is a map, not a tileset."),
            (
                Kind::Tileset,
                bmp(12, 8, 8),
                "This is a banner, not a tileset.",
            ),
            (
                Kind::Tileset,
                png(304, 160),
                "A tileset is a BMP, not a PNG.",
            ),
            (
                Kind::Tileset,
                bmp(300, 160, 8),
                "A tileset is 304×160; this image is 300×160.",
            ),
            (
                Kind::Banner,
                bmp(304, 160, 8),
                "This is a tileset, not a banner.",
            ),
            (Kind::Banner, png(12, 8), "A banner is a BMP, not a PNG."),
            (
                Kind::Banner,
                bmp(13, 8, 8),
                "A banner is 12×8; this image is 13×8.",
            ),
            (
                Kind::Graphic,
                bmp(304, 160, 8),
                "This is a tileset, not a graphic.",
            ),
            (Kind::Graphic, map(None), "This is a map, not a graphic."),
            (
                Kind::Graphic,
                png(100, 100),
                "This image is 100×100, which is no stock sheet's size.",
            ),
        ];
        for (want, bytes, why) in cases {
            let (c, m) = code(check(*want, None, bytes));
            assert_eq!(c, "wrong_kind", "{why}");
            assert_eq!(m, *why);
        }
    }

    #[test]
    fn every_stock_size_is_detected_and_shared_sizes_need_a_sheet() {
        for sheet in SHEETS {
            assert_eq!(sheet.width % sheet.frame_width, 0, "{}", sheet.name);
            assert_eq!(sheet.height % sheet.frame_height, 0, "{}", sheet.name);
            let bytes = png(sheet.width, sheet.height);
            let fits = sheets_of(sheet.width, sheet.height);
            if fits.len() == 1 {
                let c = check(Kind::Graphic, None, &bytes).expect(sheet.name);
                assert_eq!(c.sheet, Some(sheet.name));
            } else {
                let (c, m) = code(check(Kind::Graphic, None, &bytes));
                assert_eq!(c, "which_sheet", "{}", sheet.name);
                assert!(m.contains(sheet.name), "{m}");
            }
            let c = check(Kind::Graphic, Some(sheet.name), &bytes).expect(sheet.name);
            assert_eq!(c.sheet, Some(sheet.name));
        }
        assert_eq!(
            sheets_of(160, 16).len(),
            4,
            "prizes, shield, super, warppnt"
        );
        assert_eq!(sheets_of(360, 144).len(), 8, "ship1 to ship8");
        for name in [
            "engyfont", "hlthbar", "icons", "icondoor", "tallfont", "colors",
        ] {
            let sheet = SHEETS.iter().find(|s| s.name == name).expect(name);
            assert_eq!(
                sheets_of(sheet.width, sheet.height).len(),
                1,
                "{name} shares its size with no other sheet"
            );
        }
        let (c, m) = code(check(Kind::Graphic, Some("bombs"), &png(160, 16)));
        assert_eq!(
            (c, m.as_str()),
            ("wrong_kind", "This image is 160×16; bombs is 160×208.")
        );
        let (c, _) = code(check(Kind::Graphic, Some("nope"), &png(160, 16)));
        assert_eq!(c, "invalid_file");
        let (c, _) = code(check(Kind::Map, Some("bombs"), &map(None)));
        assert_eq!(c, "invalid_file");
    }

    #[test]
    fn broken_and_unknown_bytes_are_refused() {
        let (c, _) = code(check(Kind::Tileset, None, &bmp(304, 160, 24)));
        assert_eq!(c, "invalid_file", "a tileset is 8-bit");
        let (c, _) = code(check(Kind::Banner, None, &bmp(12, 8, 4)));
        assert_eq!(c, "invalid_file", "a banner is 8-bit");
        let mut cut = bmp(304, 160, 8);
        cut.truncate(cut.len() - 1);
        assert_eq!(
            code(check(Kind::Tileset, None, &cut)).1,
            "This BMP is cut short."
        );
        let mut broken = bmp(12, 8, 8);
        broken[28] = 7;
        assert_eq!(
            code(check(Kind::Banner, None, &broken)).1,
            "This BMP's header is broken."
        );
        let mut huge = png(10, 10);
        huge[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        assert_eq!(code(check(Kind::Graphic, None, &huge)).0, "invalid_file");
        assert_eq!(
            code(check(Kind::Map, None, b"<html>")).1,
            "This is not a map, a tileset, a graphic, a banner, a map object or a level file."
        );
        assert_eq!(
            code(check(Kind::Map, None, &[0, 0, 0, 0])).0,
            "invalid_file",
            "an empty tile"
        );
    }
}
