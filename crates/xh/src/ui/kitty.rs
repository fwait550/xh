//! Native Kitty graphics protocol output. Plain terminals keep the half-block
//! renderer in `pictures`; capable terminals replace it with one transmission
//! per thumbnail and small placement commands on subsequent frames.
use super::Line;
use crate::raster::Raster;
use base64::prelude::{BASE64_STANDARD, Engine as _};
use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;

const CHUNK: usize = 4096;
const MAX_IMAGES: usize = 32;

// Both XT and Kitty accept this one-pixel RGB query. The reply echoes
// the ID and the terminal never stores or displays the probe image.
#[cfg(unix)]
pub(super) const QUERY: &[u8] = b"\x1b_Ga=q,i=7854139,s=1,v=1,t=d,f=24;AAAA\x1b\\";
pub(super) const QUERY_REPLY: &[u8] = b"\x1b_Gi=7854139;";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Support {
    Disabled,
    Probe,
    Enabled,
}

pub(super) fn detect(remote: bool) -> Support {
    detect_from(remote, |name| std::env::var(name).ok())
}

fn detect_from(remote: bool, get: impl Fn(&str) -> Option<String>) -> Support {
    let term = get("TERM").unwrap_or_default().trim().to_ascii_lowercase();
    if matches!(term.as_str(), "dumb" | "linux")
        || term.starts_with("screen")
        || term.starts_with("tmux")
        || get("TMUX").is_some_and(|value| !value.trim().is_empty())
        || get("STY").is_some_and(|value| !value.trim().is_empty())
    {
        return Support::Disabled;
    }
    let program = get("TERM_PROGRAM")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if matches!(program.as_str(), "kitty" | "xt" | "ghostty" | "wezterm")
        || term.contains("kitty")
        || term.contains("ghostty")
        || get("KITTY_WINDOW_ID").is_some_and(|value| !value.trim().is_empty())
    {
        Support::Enabled
    } else if remote {
        Support::Probe
    } else {
        Support::Disabled
    }
}

pub(super) struct Kitty {
    next_image: u32,
    next_placement: u32,
    tick: u64,
    images: HashMap<u64, Sent>,
    active: Vec<Active>,
}

struct Sent {
    id: u32,
    _image: Raster,
    last_used: u64,
}

struct Active {
    image: u32,
    placement: u32,
    key: u64,
    x: usize,
    y: usize,
    cols: usize,
    rows: usize,
    crop: Option<(usize, usize, usize, usize)>,
}

#[derive(Clone)]
struct Desired {
    key: u64,
    image: Raster,
    x: usize,
    y: usize,
    cols: usize,
    rows: usize,
    crop: Option<(usize, usize, usize, usize)>,
}

struct Group {
    image: Raster,
    x: usize,
    source_x: usize,
    cols: usize,
    total_cols: usize,
    rows: usize,
    min_row: usize,
    max_row: usize,
}

impl Kitty {
    pub(super) fn new() -> Self {
        Self {
            next_image: 1,
            next_placement: 1,
            tick: 0,
            images: HashMap::new(),
            active: Vec::new(),
        }
    }

    fn image_id(&mut self) -> u32 {
        let id = self.next_image;
        self.next_image = self.next_image.checked_add(1).unwrap_or(1);
        id
    }

    fn placement_id(&mut self) -> u32 {
        let id = self.next_placement;
        self.next_placement = self.next_placement.checked_add(1).unwrap_or(1);
        id
    }

    #[cfg(test)]
    fn render(&mut self, out: &mut Vec<u8>, lines: &[Line]) {
        self.render_with_draft(out, lines, &[], &[]);
    }

    pub(super) fn render_with_draft(
        &mut self,
        out: &mut Vec<u8>,
        lines: &[Line],
        thumbnails: &[Option<Raster>],
        images: &[crate::protocol::ImageData],
    ) {
        let desired = collect(lines);
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let mut stale = std::mem::take(&mut self.active);
        let mut active = Vec::with_capacity(desired.len());
        for desired in desired {
            let image_id = match self.images.get_mut(&desired.key) {
                Some(sent) => {
                    sent.last_used = tick;
                    sent.id
                }
                None => {
                    let id = self.image_id();
                    // Screenshots often encode smaller at full resolution than
                    // their raw RGB thumbnail. Tool previews never hold the original.
                    let png = thumbnails.iter().zip(images).find_map(|(thumb, source)| {
                        let thumb = thumb.as_ref()?;
                        let (w, h, rgb) = thumb.pixels();
                        (desired.crop.is_none()
                            && rgb.as_ptr() as usize as u64 == desired.key
                            && thumb.size() != (w, h)
                            && source.mime == "image/png"
                            && source.data.len() <= rgb.len() * 4 / 3
                            && source
                                .data
                                .as_bytes()
                                .iter()
                                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(b)))
                        .then_some(source.data.as_str())
                    });
                    if !transmit(out, &desired.image, id, png) {
                        continue;
                    }
                    self.images.insert(
                        desired.key,
                        Sent {
                            id,
                            _image: desired.image.clone(),
                            last_used: tick,
                        },
                    );
                    id
                }
            };
            let same = |a: &Active| {
                a.image == image_id
                    && a.key == desired.key
                    && a.x == desired.x
                    && a.y == desired.y
                    && a.cols == desired.cols
                    && a.rows == desired.rows
                    && a.crop == desired.crop
            };
            if let Some(pos) = stale.iter().position(same) {
                active.push(stale.remove(pos));
                continue;
            }
            let placement_id = self.placement_id();
            move_to(out, desired.x, desired.y);
            let mut control = format!(
                "a=p,i={image_id},p={placement_id},c={},r={},C=1,q=2",
                desired.cols, desired.rows
            );
            if let Some((x, y, w, h)) = desired.crop {
                control.push_str(&format!(",x={x},y={y},w={w},h={h}"));
            }
            apc(out, &control, &[]);
            active.push(Active {
                image: image_id,
                placement: placement_id,
                key: desired.key,
                x: desired.x,
                y: desired.y,
                cols: desired.cols,
                rows: desired.rows,
                crop: desired.crop,
            });
        }
        for stale in stale {
            delete_placement(out, stale.image, stale.placement);
        }
        self.active = active;
        if self.images.len() > MAX_IMAGES {
            let mut candidates: Vec<_> = self
                .images
                .iter()
                .filter(|(_, sent)| sent.last_used != tick)
                .map(|(key, sent)| (sent.last_used, *key, sent.id))
                .collect();
            candidates.sort_unstable();
            let excess = self.images.len() - MAX_IMAGES;
            for (_, key, id) in candidates.into_iter().take(excess) {
                delete_image(out, id);
                self.images.remove(&key);
            }
        }
    }

    /// Remove own stored thumbnails before leaving the screen.
    pub(super) fn cleanup(&mut self, out: &mut Vec<u8>) {
        for sent in self.images.values() {
            delete_image(out, sent.id);
        }
        self.images.clear();
        self.active.clear();
    }
}

fn collect(lines: &[Line]) -> Vec<Desired> {
    let mut groups: BTreeMap<(isize, usize, u64), Group> = BTreeMap::new();
    for (row, line) in lines.iter().enumerate() {
        for pic in &line.pictures {
            let anchor = row as isize - pic.y as isize;
            let group = groups
                .entry((anchor, pic.x, pic.key))
                .or_insert_with(|| Group {
                    image: pic.image.clone(),
                    x: pic.x,
                    source_x: pic.source_x,
                    cols: pic.cols,
                    total_cols: pic.total_cols,
                    rows: pic.rows,
                    min_row: row,
                    max_row: row,
                });
            group.min_row = group.min_row.min(row);
            group.max_row = group.max_row.max(row);
        }
    }
    let mut desired = Vec::with_capacity(groups.len());
    for ((anchor, _, key), group) in groups {
        if group.total_cols == 0 || group.rows == 0 || group.cols == 0 {
            continue;
        }
        let top_omitted = (group.min_row as isize - anchor).max(0) as usize;
        let visible = group
            .max_row
            .saturating_sub(group.min_row)
            .saturating_add(1)
            .min(group.rows.saturating_sub(top_omitted));
        if visible == 0 {
            continue;
        }
        let (tw, th, rgb) = group.image.pixels();
        if tw == 0 || th == 0 || rgb.len() != tw.saturating_mul(th).saturating_mul(3) {
            continue;
        }
        let sx = scaled(group.source_x, group.total_cols, tw).min(tw - 1);
        let sx2 = scaled(group.source_x + group.cols, group.total_cols, tw)
            .max(sx + 1)
            .min(tw);
        let sy = scaled(top_omitted, group.rows, th).min(th - 1);
        let sy2 = scaled(top_omitted + visible, group.rows, th)
            .max(sy + 1)
            .min(th);
        let full = group.source_x == 0
            && group.cols == group.total_cols
            && top_omitted == 0
            && visible == group.rows;
        let crop = (!full).then_some((sx, sy, sx2 - sx, sy2 - sy));
        desired.push(Desired {
            key,
            image: group.image,
            x: group.x,
            y: group.min_row,
            cols: group.cols,
            rows: visible,
            crop,
        });
    }
    desired
}

fn scaled(start: usize, cells: usize, pixels: usize) -> usize {
    if cells == 0 {
        return 0;
    }
    ((start * pixels + cells / 2) / cells).min(pixels)
}

fn transmit(out: &mut Vec<u8>, image: &Raster, id: u32, png: Option<&str>) -> bool {
    let (width, height, rgb) = image.pixels();
    if width == 0 || height == 0 || rgb.len() != width.saturating_mul(height).saturating_mul(3) {
        return false;
    }
    let rgb_data;
    let (encoded, format) = if let Some(data) = png {
        (data, format!("f=100,i={id}"))
    } else {
        rgb_data = BASE64_STANDARD.encode(rgb);
        (
            rgb_data.as_str(),
            format!("f=24,i={id},s={width},v={height}"),
        )
    };
    if encoded.is_empty() {
        return false;
    }
    let mut start = 0;
    let mut first = true;
    while start < encoded.len() {
        let end = (start + CHUNK).min(encoded.len());
        let last = end == encoded.len();
        let control = if first {
            format!("a=t,t=d,{format},q=2,m={}", u8::from(!last))
        } else if last {
            "m=0".to_string()
        } else {
            "m=1".to_string()
        };
        apc(out, &control, &encoded.as_bytes()[start..end]);
        first = false;
        if last {
            break;
        }
        start = end;
    }
    true
}

fn apc(out: &mut Vec<u8>, control: &str, payload: &[u8]) {
    out.extend_from_slice(b"\x1b_G");
    out.extend_from_slice(control.as_bytes());
    if !payload.is_empty() {
        out.push(b';');
        out.extend_from_slice(payload);
    }
    out.extend_from_slice(b"\x1b\\");
}

fn delete_placement(out: &mut Vec<u8>, image: u32, placement: u32) {
    let control = format!("a=d,d=i,i={image},p={placement},q=2");
    apc(out, &control, &[]);
}

fn delete_image(out: &mut Vec<u8>, image: u32) {
    let control = format!("a=d,d=I,i={image},q=2");
    apc(out, &control, &[]);
}

fn move_to(out: &mut Vec<u8>, column: usize, row: usize) {
    let _ = write!(
        out,
        "\x1b[{};{}H",
        row.saturating_add(1),
        column.saturating_add(1)
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Tone;
    use crate::ui::pictures;
    use image::ImageEncoder;
    use image::{ExtendedColorType, Rgb, RgbImage, codecs::png::PngEncoder};

    fn raster(w: u32, h: u32) -> Raster {
        let mut png = Vec::new();
        let img = RgbImage::from_fn(w, h, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        });
        PngEncoder::new(&mut png)
            .write_image(img.as_raw(), w, h, ExtendedColorType::Rgb8)
            .unwrap();
        Raster::decode(&png).unwrap()
    }

    fn apcs(bytes: &[u8]) -> Vec<String> {
        let mut result = Vec::new();
        let mut rest = bytes;
        while let Some(start) = rest.windows(3).position(|w| w == b"\x1b_G") {
            let after = &rest[start + 3..];
            let end = after
                .windows(2)
                .position(|w| w == b"\x1b\\")
                .expect("APC terminator");
            result.push(String::from_utf8_lossy(&after[..end]).into_owned());
            rest = &after[end + 2..];
        }
        result
    }

    #[test]
    fn detects_only_known_graphics_terminals() {
        let detect = |pairs: &[(&str, &str)]| {
            detect_from(false, |name| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_string())
            }) == Support::Enabled
        };
        assert!(detect(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "xt")
        ]));
        assert!(detect(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "kitty")
        ]));
        assert!(detect(&[("TERM", "xterm-ghostty")]));
        assert!(detect(&[("TERM_PROGRAM", "WezTerm")]));
        assert!(detect(&[("TERM", "xterm-kitty")]));
        assert!(detect(&[("KITTY_WINDOW_ID", "7")]));
        assert!(!detect(&[("TERM", "xterm-256color")]));
        assert!(!detect(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "Apple_Terminal")
        ]));
        assert!(!detect(&[("TERM", "dumb")]));
        assert!(!detect(&[
            ("TERM", "screen-256color"),
            ("TERM_PROGRAM", "xt")
        ]));
        assert!(!detect(&[
            ("TERM", "tmux-256color"),
            ("TERM_PROGRAM", "xt")
        ]));
        assert!(!detect(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "xt"),
            ("TMUX", "/tmp/tmux-0/default,1,0")
        ]));
        assert!(!detect(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "kitty"),
            ("STY", "1.pts")
        ]));
    }

    #[test]
    fn only_probe_unknown_remote_terminals_outside_multiplexers() {
        for (key, value, expected) in [
            ("TERM", "xterm-256color", Support::Probe),
            ("TERM_PROGRAM", "xt", Support::Enabled),
            ("TERM", "dumb", Support::Disabled),
            ("TERM", "screen-256color", Support::Disabled),
            ("TERM", "tmux-256color", Support::Disabled),
            ("STY", "1.pts", Support::Disabled),
            ("TMUX", "/tmp/1", Support::Disabled),
        ] {
            assert_eq!(
                detect_from(true, |name| (name == key).then(|| value.to_owned())),
                expected
            );
        }
    }

    #[test]
    fn sends_small_full_resolution_png_once_for_its_own_draft() {
        let mut bytes = Vec::new();
        let raw = RgbImage::from_pixel(1280, 212, Rgb([0x31, 0x52, 0x89]));
        PngEncoder::new(&mut bytes)
            .write_image(raw.as_raw(), 1280, 212, ExtendedColorType::Rgb8)
            .unwrap();
        let pic = Raster::decode(&bytes).unwrap();
        let lines: Vec<_> = (0..6).map(|y| pictures::row(&pic, 88, 6, y)).collect();
        let mut kitty = Kitty::new();
        let mut first = Vec::new();
        let thumbnails = [Some(pic)];
        let draft = [crate::protocol::ImageData::from_bytes(&bytes).unwrap()];
        kitty.render_with_draft(&mut first, &lines, &thumbnails, &draft);
        let commands = apcs(&first);
        assert!(commands[0].starts_with("a=t,t=d,f=100,"));
        let sent: String = commands
            .iter()
            .filter_map(|c| c.split_once(';').map(|(_, data)| data))
            .collect();
        assert_eq!(BASE64_STANDARD.decode(sent).unwrap(), bytes);
        let mut again = Vec::new();
        kitty.render_with_draft(&mut again, &lines, &thumbnails, &draft);
        assert!(again.is_empty());
    }

    #[test]
    fn transmits_rgb_once_and_places_without_resending() {
        let pic = raster(48, 32);
        let lines: Vec<_> = (0..8).map(|y| pictures::row(&pic, 12, 8, y)).collect();
        let mut kitty = Kitty::new();
        let mut first = Vec::new();
        kitty.render(&mut first, &lines);
        let commands = apcs(&first);
        assert!(commands[0].starts_with("a=t,"));
        let transmit_cmds: Vec<_> = commands
            .iter()
            .filter(|c| c.starts_with("a=t,") || c.starts_with("m="))
            .collect();
        assert!(transmit_cmds.len() > 1, "large RGB must be chunked");
        assert!(transmit_cmds[0].contains("f=24,i=1,s=48,v=32"));
        assert!(transmit_cmds[0].contains(",m=1;"));
        assert!(transmit_cmds.last().unwrap().starts_with("m=0;"));
        assert_eq!(commands.iter().filter(|c| c.starts_with("a=p,")).count(), 1);
        let place = commands.iter().find(|c| c.starts_with("a=p,")).unwrap();
        assert!(place.contains("i=1,p=1,c=12,r=8,C=1"));
        assert!(!place.contains("x="));

        let mut repeated = Vec::new();
        kitty.render(&mut repeated, &lines);
        assert!(
            repeated.is_empty(),
            "unchanged placements must not be replayed"
        );

        let mut moved = lines.clone();
        moved.insert(0, Line::default());
        let mut third = Vec::new();
        kitty.render(&mut third, &moved);
        let commands = apcs(&third);
        assert!(
            !commands
                .iter()
                .any(|c| c.starts_with("a=t,") || c.starts_with("m="))
        );
        assert!(commands.iter().any(|c| c == "a=d,d=i,i=1,p=1,q=2"));
        assert!(
            commands
                .iter()
                .any(|c| c.starts_with("a=p,i=1,p=2,c=12,r=8,"))
        );

        let mut cleanup = Vec::new();
        kitty.cleanup(&mut cleanup);
        let commands = apcs(&cleanup);
        assert_eq!(commands, vec!["a=d,d=I,i=1,q=2"]);
    }

    #[test]
    fn cache_is_bounded_and_releases_old_terminal_images() {
        let mut kitty = Kitty::new();
        let mut last = Vec::new();
        for _ in 0..=MAX_IMAGES {
            let pic = raster(4, 2);
            last.clear();
            kitty.render(&mut last, &[pictures::row(&pic, 2, 1, 0)]);
        }
        assert_eq!(kitty.images.len(), MAX_IMAGES);
        let commands = apcs(&last);
        assert!(commands.iter().any(|c| c == "a=d,d=I,i=1,q=2"));
    }

    #[test]
    fn clipped_views_crop_source_without_changing_layout() {
        let pic = raster(64, 40);
        // A picture whose first two rows are above the visible viewport.
        let mut line = pictures::row(&pic, 10, 5, 0);
        line.pictures[0].y = 2;
        let mut next = pictures::row(&pic, 10, 5, 0);
        next.pictures[0].y = 3;
        let desired = collect(&[line, next]);
        assert_eq!(desired.len(), 1);
        let d = &desired[0];
        assert_eq!((d.x, d.y), (0, 0));
        assert_eq!((d.cols, d.rows), (10, 2));
        let (sx, sy, sw, sh) = d.crop.expect("clipped view needs a source rectangle");
        assert_eq!(sx, 0);
        assert_eq!(sw, 64);
        assert!(sy >= 16 && sy + sh <= 40);
        assert!(sh < 40);
    }

    #[test]
    fn horizontal_clipping_keeps_cell_width_and_source_offset() {
        let pic = raster(30, 10);
        let row = pictures::row(&pic, 10, 5, 0);
        let mut clipped = Line::default();
        clipped.append_range(&row, 3..24); // cells 1..=7 of the picture row
        assert_eq!(clipped.width(), 7);
        assert_eq!(clipped.pictures.len(), 1);
        assert_eq!(clipped.pictures[0].x, 0);
        assert_eq!(clipped.pictures[0].source_x, 1);
        assert_eq!(clipped.pictures[0].cols, 7);
        let mut blank = Line::default();
        blank.fill(Tone::Text, 2);
        blank.inset(4);
        blank.append(&row);
        assert_eq!(blank.pictures[0].x, 6);
    }
}
