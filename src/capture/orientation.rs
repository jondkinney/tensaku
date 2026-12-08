//! Turning a captured frame the right way up on a rotated or mirrored
//! output.
//!
//! wlr-screencopy has no event that says how a frame is oriented, and
//! compositors disagree about it:
//!
//! - wlroots compositors (Sway, river, …) and Hyprland up to 0.56 hand
//!   back the panel's own buffer. On a monitor turned to portrait that
//!   frame is landscape with the picture lying on its side, and the client
//!   has to undo the output's transform, which is what `grim` does.
//! - Hyprland 0.57 and later render every capture upright already
//!   (hyprwm/Hyprland#15714, "render: always render in normal transform").
//!   Undoing the transform there would turn a correct frame sideways.
//!
//! A frame that is a quarter turn off shows it in its shape: the caller
//! asked for a tall region and got a wide buffer. That settles the common
//! case, a portrait monitor, on any compositor. A half turn or a mirror
//! leaves the shape alone, so for those, and for a square region, the
//! compositor's known habit decides.

use std::process::Command;
use std::sync::OnceLock;

use wayland_client::protocol::wl_output::Transform;

/// True for the transforms that swap an output's width and height.
pub fn is_quarter_turn(transform: Transform) -> bool {
    matches!(
        transform,
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
    )
}

/// Whether a frame of `frame` pixels, captured from an output with
/// `transform`, still has to be turned upright.
///
/// `upright_shape` is the width and height the frame has when it is the
/// right way up, in any unit: only which side is longer matters. `None`
/// when that is not known. `compositor_turns` says the compositor
/// delivers upright frames by itself.
pub fn needs_turning(
    transform: Transform,
    upright_shape: Option<(i32, i32)>,
    frame: (u32, u32),
    compositor_turns: bool,
) -> bool {
    if transform == Transform::Normal {
        return false;
    }
    if is_quarter_turn(transform)
        && let Some((width, height)) = upright_shape
        && width != height
        && frame.0 != frame.1
    {
        // The shape is evidence, and beats what we believe about the
        // compositor: an upright frame is wide exactly when the region is.
        return (width > height) != (frame.0 > frame.1);
    }
    !compositor_turns
}

/// Undo `transform` on tightly packed RGBA pixels: the result is the
/// picture as it appears on the screen, with its new width and height.
pub fn turn_upright(
    rgba: &[u8],
    width: usize,
    height: usize,
    transform: Transform,
) -> (Vec<u8>, usize, usize) {
    if transform == Transform::Normal {
        return (rgba.to_vec(), width, height);
    }
    let (out_width, out_height) = if is_quarter_turn(transform) {
        (height, width)
    } else {
        (width, height)
    };
    let mut out = Vec::with_capacity(rgba.len());
    for y in 0..out_height {
        for x in 0..out_width {
            // Where this upright pixel sits in the frame as delivered.
            // `wl_output` counts its turns counter-clockwise, so a frame
            // from a `_90` output is put right by a clockwise quarter turn.
            let (from_x, from_y) = match transform {
                Transform::_90 => (y, out_width - 1 - x),
                Transform::_180 => (out_width - 1 - x, out_height - 1 - y),
                Transform::_270 => (out_height - 1 - y, x),
                Transform::Flipped => (out_width - 1 - x, y),
                Transform::Flipped90 => (y, x),
                Transform::Flipped180 => (x, out_height - 1 - y),
                Transform::Flipped270 => (out_height - 1 - y, out_width - 1 - x),
                _ => (x, y),
            };
            let at = (from_y * width + from_x) * 4;
            out.extend_from_slice(&rgba[at..at + 4]);
        }
    }
    (out, out_width, out_height)
}

/// Does this compositor deliver upright frames from a rotated output?
/// True for Hyprland 0.57 and later; asked once per process, and only
/// when a capture meets a transformed output.
pub fn compositor_delivers_upright_frames() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| {
        let on_hyprland = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some();
        let version = on_hyprland
            .then(|| {
                Command::new("hyprctl")
                    .args(["version", "-j"])
                    .output()
                    .ok()
                    .filter(|output| output.status.success())
                    .and_then(|output| {
                        parse_hyprland_version(&String::from_utf8_lossy(&output.stdout))
                    })
            })
            .flatten();
        delivers_upright_frames(on_hyprland, version)
    })
}

/// Hyprland has rendered captures upright since 0.57.0. A Hyprland that
/// cannot be asked its version (no `hyprctl` in a sandbox, say) is taken
/// for a current one: that is the case that grows more likely with time.
/// Everything else is taken to deliver the panel's own buffer, as wlroots
/// does.
fn delivers_upright_frames(on_hyprland: bool, hyprland_version: Option<(u32, u32)>) -> bool {
    on_hyprland && hyprland_version.is_none_or(|version| version >= (0, 57))
}

/// Major and minor version from `hyprctl version -j`.
fn parse_hyprland_version(json: &str) -> Option<(u32, u32)> {
    let value = json
        .lines()
        .find_map(|line| line.trim().strip_prefix("\"version\":"))?;
    let mut parts = value
        .trim()
        .trim_matches(|c| c == '"' || c == ',')
        .split('.')
        .map(|part| {
            let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u32>().ok()
        });
    Some((parts.next()??, parts.next()??))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 3x2 frame with a different value in every pixel:
    ///
    /// ```text
    /// 0 1 2
    /// 3 4 5
    /// ```
    fn frame() -> Vec<u8> {
        (0u8..6).flat_map(|n| [n, n, n, 255]).collect()
    }

    /// The first byte of every pixel, row by row.
    fn values(rgba: &[u8]) -> Vec<u8> {
        rgba.as_chunks::<4>().0.iter().map(|px| px[0]).collect()
    }

    fn turned(transform: Transform) -> (Vec<u8>, usize, usize) {
        let (rgba, width, height) = turn_upright(&frame(), 3, 2, transform);
        assert_eq!(rgba.len(), width * height * 4);
        assert!(rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
        (values(&rgba), width, height)
    }

    /// Each case was checked against `grim` on Sway 1.12 (wlroots 0.20):
    /// the frame Sway delivers for an output reporting that transform,
    /// turned this way, is `grim`'s picture of the same screen. Sway's own
    /// `transform 90` setting counts clockwise and reaches clients as
    /// `_270`; these are the values clients see.
    #[test]
    fn every_transform_is_undone() {
        assert_eq!(turned(Transform::Normal), (vec![0, 1, 2, 3, 4, 5], 3, 2));
        // A quarter turn clockwise.
        assert_eq!(turned(Transform::_90), (vec![3, 0, 4, 1, 5, 2], 2, 3));
        assert_eq!(turned(Transform::_180), (vec![5, 4, 3, 2, 1, 0], 3, 2));
        // A quarter turn counter-clockwise.
        assert_eq!(turned(Transform::_270), (vec![2, 5, 1, 4, 0, 3], 2, 3));
        // Mirrored left to right.
        assert_eq!(turned(Transform::Flipped), (vec![2, 1, 0, 5, 4, 3], 3, 2));
        // Across the main diagonal.
        assert_eq!(turned(Transform::Flipped90), (vec![0, 3, 1, 4, 2, 5], 2, 3));
        // Mirrored top to bottom.
        assert_eq!(
            turned(Transform::Flipped180),
            (vec![3, 4, 5, 0, 1, 2], 3, 2)
        );
        // Across the other diagonal.
        assert_eq!(
            turned(Transform::Flipped270),
            (vec![5, 2, 4, 1, 3, 0], 2, 3)
        );
    }

    #[test]
    fn a_quarter_turn_and_its_opposite_cancel() {
        let (rgba, width, height) = turn_upright(&frame(), 3, 2, Transform::_90);
        let (back, width, height) = turn_upright(&rgba, width, height, Transform::_270);
        assert_eq!(
            (values(&back), width, height),
            (vec![0, 1, 2, 3, 4, 5], 3, 2)
        );
    }

    /// The report: a 1080x1920 portrait region came back 1920x1080.
    #[test]
    fn a_sideways_frame_is_turned_whatever_the_compositor() {
        for compositor_turns in [false, true] {
            assert!(needs_turning(
                Transform::_270,
                Some((1080, 1920)),
                (1920, 1080),
                compositor_turns
            ));
        }
    }

    /// Hyprland 0.57 delivers the same region as 1080x1920. Turning it
    /// again is the mistake this module exists to avoid.
    #[test]
    fn a_frame_that_is_already_upright_is_left_alone() {
        for compositor_turns in [false, true] {
            assert!(!needs_turning(
                Transform::_270,
                Some((1080, 1920)),
                (1080, 1920),
                compositor_turns
            ));
            assert!(!needs_turning(
                Transform::Normal,
                Some((1920, 1080)),
                (1920, 1080),
                compositor_turns
            ));
        }
        // A 2x output: the shape is compared, not the size.
        assert!(!needs_turning(
            Transform::_90,
            Some((540, 960)),
            (1080, 1920),
            false
        ));
    }

    /// A half turn, a mirror, and a square region look the same either
    /// way, so what is known about the compositor decides.
    #[test]
    fn the_compositor_decides_when_the_shape_cannot() {
        for (transform, shape, frame) in [
            (Transform::_180, Some((1920, 1080)), (1920, 1080)),
            (Transform::Flipped, Some((1920, 1080)), (1920, 1080)),
            (Transform::Flipped180, Some((300, 200)), (300, 200)),
            (Transform::_90, Some((400, 400)), (400, 400)),
            (Transform::_270, None, (1920, 1080)),
        ] {
            assert!(needs_turning(transform, shape, frame, false));
            assert!(!needs_turning(transform, shape, frame, true));
        }
    }

    #[test]
    fn hyprland_version_is_read_from_hyprctl() {
        let json = "{\n    \"branch\": \"v0.57.2\",\n    \"version\": \"0.57.2\",\n    \"tag\": \"v0.57.2\"\n}";
        assert_eq!(parse_hyprland_version(json), Some((0, 57)));
        assert_eq!(
            parse_hyprland_version("{\n  \"version\": \"0.56.2-git\",\n}"),
            Some((0, 56))
        );
        assert_eq!(
            parse_hyprland_version("{\n  \"version\": \"1.0\"\n}"),
            Some((1, 0))
        );
        assert_eq!(parse_hyprland_version("{\n  \"tag\": \"v0.57.2\"\n}"), None);
        assert_eq!(parse_hyprland_version("not json"), None);
    }

    #[test]
    fn upright_captures_start_with_hyprland_0_57() {
        assert!(!delivers_upright_frames(true, Some((0, 55))));
        assert!(!delivers_upright_frames(true, Some((0, 56))));
        assert!(delivers_upright_frames(true, Some((0, 57))));
        assert!(delivers_upright_frames(true, Some((0, 58))));
        assert!(delivers_upright_frames(true, Some((1, 0))));
    }

    #[test]
    fn a_hyprland_that_cannot_be_asked_is_taken_for_a_current_one() {
        assert!(delivers_upright_frames(true, None));
    }

    #[test]
    fn other_compositors_leave_the_turning_to_the_client() {
        assert!(!delivers_upright_frames(false, None));
        assert!(!delivers_upright_frames(false, Some((0, 57))));
    }
}
