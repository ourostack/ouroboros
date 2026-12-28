//! What a HEIC or AVIF file says about the picture to show: which of its images that is, whether
//! it is stored in tiles, and how to turn it. ffmpeg before 9 takes one tile for the picture and
//! leaves out the turn. The boxes are those of ISO/IEC 14496-12 and 23008-12.

/// The image to show.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Photo {
    /// Its item number, which ffmpeg keeps as the ID of the stream or the group of tiles.
    pub id: u32,
    pub in_tiles: bool,
    /// Whether it is one coded image, not one made from others.
    pub alone: bool,
    /// ffmpeg's filters that turn it the right way up, in order.
    pub turns: Vec<&'static str>,
}

/// `None` when `file` isn't such a file. One that holds a video too is left to ffmpeg, unless its
/// image is in tiles.
pub(crate) fn photo(file: &[u8]) -> Result<Option<Photo>, String> {
    let Some(meta) = child(file, b"meta") else {
        return Ok(None);
    };
    let only_a_photo = child(file, b"ftyp").is_some() && child(file, b"moov").is_none();
    match main_image(meta) {
        Some(photo) if only_a_photo || photo.in_tiles => Ok(Some(photo)),
        None if only_a_photo => Err("the file doesn't say which image to show".into()),
        _ => Ok(None),
    }
}

fn main_image(meta: &[u8]) -> Option<Photo> {
    let meta = meta.get(4..)?;
    let mut main = child(meta, b"pitm")?;
    let id_size = if version(&mut main)? == 0 { 2 } else { 4 };
    let id = number(&mut main, id_size)?;

    let mut items = child(meta, b"iinf")?;
    let count_size = if version(&mut items)? == 0 { 2 } else { 4 };
    number(&mut items, count_size)?;
    let kind = boxes(items).find_map(|(_, mut item)| {
        let id_size = if version(&mut item)? < 3 { 2 } else { 4 };
        let this = number(&mut item, id_size)?;
        (this == id).then(|| item.get(2..6))?
    })?;

    let properties = child(meta, b"iprp")?;
    let all: Vec<_> = boxes(child(properties, b"ipco")?).collect();
    let mut turns = Vec::new();
    for (_, mut uses) in boxes(properties).filter(|(name, _)| name == b"ipma") {
        let wide = uses.get(3)? & 1 == 1;
        let id_size = if version(&mut uses)? == 0 { 2 } else { 4 };
        for _ in 0..number(&mut uses, 4)? {
            let this = number(&mut uses, id_size)?;
            for _ in 0..number(&mut uses, 1)? {
                // The top bit says whether a reader must know the property.
                let at = if wide {
                    number(&mut uses, 2)? & 0x7fff
                } else {
                    number(&mut uses, 1)? & 0x7f
                };
                if this != id || at == 0 {
                    continue;
                }
                let (name, value) = all.get(at as usize - 1)?;
                match (name, value.first()) {
                    // Quarter turns, anticlockwise.
                    (b"irot", Some(quarters)) => match quarters & 3 {
                        1 => turns.push("transpose=cclock"),
                        2 => turns.extend(["hflip", "vflip"]),
                        3 => turns.push("transpose=clock"),
                        _ => {}
                    },
                    (b"imir", Some(axis)) => {
                        turns.push(if axis & 1 == 0 { "vflip" } else { "hflip" });
                    }
                    _ => {}
                }
            }
        }
    }
    Some(Photo {
        id,
        in_tiles: kind == b"grid",
        alone: matches!(kind, b"hvc1" | b"av01"),
        turns,
    })
}

/// Each box in `rest`, as its name and content, up to one that is cut off.
fn boxes(mut rest: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let mut head = rest;
        let size = number(&mut head, 4)?;
        let name = *head.first_chunk()?;
        let (start, end) = match size {
            0 => (8, rest.len()),
            1 => {
                let long = u64::from_be_bytes(*rest.get(8..)?.first_chunk()?);
                (16, usize::try_from(long).ok()?)
            }
            size => (8, size as usize),
        };
        let content = rest.get(start..end)?;
        rest = &rest[end..];
        Some((name, content))
    })
}

fn child<'a>(of: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(of).find(|(n, _)| n == name).map(|(_, b)| b)
}

/// The version of a box that has one, leaving what follows its flags.
fn version(content: &mut &[u8]) -> Option<u32> {
    number(content, 4).map(|both| both >> 24)
}

/// Takes a big-endian number of at most 4 bytes off the front.
fn number(from: &mut &[u8], bytes: usize) -> Option<u32> {
    let (number, rest) = from.split_at_checked(bytes)?;
    *from = rest;
    Some(number.iter().fold(0, |n, b| n << 8 | u32::from(*b)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const TILES: &[u8] = include_bytes!("../tests/fixtures/portrait-in-tiles.heic");
    const ONE: &[u8] = include_bytes!("../tests/fixtures/IMG_0525.heic");

    fn with(file: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
        let at = file.windows(from.len()).position(|w| w == from).unwrap();
        let mut file = file.to_vec();
        file[at..at + to.len()].copy_from_slice(to);
        file
    }

    #[test]
    fn a_photo_says_which_image_it_shows_and_how_to_turn_it() {
        let shown = |file: &[u8]| photo(file).unwrap().unwrap();
        let tiles = shown(TILES);
        assert_eq!((tiles.id, tiles.in_tiles), (7, true));
        assert_eq!(tiles.turns, ["transpose=clock"]);
        let one = shown(ONE);
        assert_eq!((one.id, one.in_tiles), (1, false));
        assert!(one.turns.is_empty() && one.alone && !tiles.alone);
        for (turn, filters) in [
            (b"irot\x01", &["transpose=cclock"][..]),
            (b"irot\x02", &["hflip", "vflip"]),
            (b"imir\x00", &["vflip"]),
            (b"imir\x01", &["hflip"]),
        ] {
            assert_eq!(shown(&with(ONE, b"irot\x00", turn)).turns, filters);
        }
    }

    #[test]
    fn a_file_that_is_no_photo_or_is_cut_short_is_not_taken_for_one() {
        assert_eq!(photo(b"not a photo"), Ok(None));
        assert_eq!(
            photo(include_bytes!("../tests/fixtures/IMG_0524.mov")),
            Ok(None)
        );
        assert!(photo(&with(TILES, b"pitm", b"free")).is_err());
        // With a video beside it, one in tiles must still not go to ffmpeg as it is.
        let video = b"\0\0\0\x08moov";
        assert_eq!(photo(&[ONE, video].concat()), Ok(None));
        assert!(photo(&[TILES, video].concat()).unwrap().unwrap().in_tiles);
        // Whatever is missing or wrong, this ends without a panic.
        for at in 0..TILES.len() {
            let _ = photo(&TILES[..at]);
            let mut wrong = TILES.to_vec();
            wrong[at] = 0xff;
            let _ = photo(&wrong);
        }
    }
}
