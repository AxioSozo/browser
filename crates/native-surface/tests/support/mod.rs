//! Shared generators: valid messages of every kind from a seed, and byte mutators.
#![allow(dead_code)]

use native_surface::wire::*;

pub struct Rng(pub u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed ^ 0x9e37_79b9_7f4a_7c15 | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
    pub fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + self.below((hi - lo + 1) as u64) as i64
    }
    pub fn bool(&mut self) -> bool {
        self.next() & 1 == 1
    }
    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
    pub fn nonzero(&mut self) -> u64 {
        1 + self.below(u64::MAX - 1)
    }
}

pub fn utf16(rng: &mut Rng, max: usize, allow_empty: bool) -> Vec<u16> {
    let length = rng.below(max as u64 + 1) as usize;
    let length = if !allow_empty && length == 0 { 1 } else { length };
    let mut text = Vec::with_capacity(length);
    while text.len() < length {
        if text.len() + 2 <= length && rng.below(4) == 0 {
            let c = char::from_u32(0x1F600 + rng.below(64) as u32).unwrap();
            let mut buf = [0u16; 2];
            text.extend_from_slice(c.encode_utf16(&mut buf));
        } else {
            let c = char::from_u32(0x20 + rng.below(0x7000) as u32).filter(|c| (*c as u32) < 0xD800).unwrap_or('a');
            let mut buf = [0u16; 2];
            text.extend_from_slice(c.encode_utf16(&mut buf));
        }
    }
    text.truncate(length);
    // A truncated surrogate pair would be invalid: replace a trailing high surrogate.
    if let Some(last) = text.last_mut() {
        if (0xD800..0xDC00).contains(last) {
            *last = 'z' as u16;
        }
    }
    text
}

fn coord(rng: &mut Rng) -> i32 {
    rng.range(-(MAX_COORD_256 as i64), MAX_COORD_256 as i64) as i32
}

fn dim(rng: &mut Rng) -> u32 {
    1 + rng.below(MAX_DIMENSION as u64) as u32
}

fn rect_in(rng: &mut Rng, width: u32, height: u32) -> Rect {
    let x = rng.below(width as u64) as i32;
    let y = rng.below(height as u64) as i32;
    let w = 1 + rng.below((width as i32 - x) as u64) as i32;
    let h = 1 + rng.below((height as i32 - y) as u64) as i32;
    Rect { x, y, width: w, height: h }
}

fn replacement(rng: &mut Rng) -> Option<(i32, i32)> {
    if rng.bool() {
        None
    } else {
        let start = rng.below(1 << 19) as i32;
        Some((start, start + rng.below(1 << 10) as i32))
    }
}

pub fn valid_message(rng: &mut Rng) -> Msg {
    let kind = rng.pick(&Kind::ALL);
    match kind {
        Kind::Connect => {
            let mut token = [0u8; 32];
            token.iter_mut().for_each(|b| *b = rng.next() as u8);
            Msg::Connect(Connect {
                token,
                host_pid: 1 + rng.below(i32::MAX as u64 - 1) as u32,
                version_major: rng.next() as u16,
                version_minor: rng.next() as u16,
                capabilities: rng.next() & CAPS_MASK,
            })
        }
        Kind::Heartbeat => Msg::Heartbeat(Heartbeat { sequence: rng.nonzero(), host_time_ns: rng.next() }),
        Kind::BufferAdd => {
            let storage = rng.pick(Storage::ALL);
            let role = rng.pick(Role::ALL);
            let tiled = storage == Storage::DmaBuf && rng.bool();
            let side = if tiled { 2048 } else { 4096 };
            let (width, height) = if role == Role::Cursor {
                (1 + rng.below(MAX_CURSOR_DIMENSION as u64) as u32, 1 + rng.below(MAX_CURSOR_DIMENSION as u64) as u32)
            } else {
                (1 + rng.below(side) as u32, 1 + rng.below(side) as u32)
            };
            let plane_count = if tiled { 1 + rng.below(MAX_PLANES as u64) as u8 } else { 1 };
            let mut planes = [Plane::default(); MAX_PLANES];
            let mut end = 0u64;
            for plane in planes.iter_mut().take(plane_count as usize) {
                let stride = (width * 4 + rng.below(64) as u32 * 4).max(4);
                // An IOSurface's pixels start at its base address (no plane offset).
                let gap = if storage == Storage::IoSurface { 0 } else { rng.below(4096) };
                let offset = (end + gap) as u32;
                *plane = Plane { offset, stride };
                end = offset as u64 + stride as u64 * height as u64;
            }
            Msg::BufferAdd(BufferAdd {
                target: rng.nonzero(),
                total_bytes: end + rng.below(4096),
                modifier: if tiled { rng.nonzero() } else { MODIFIER_LINEAR },
                buffer_id: 1 + rng.below(u32::MAX as u64 - 1) as u32,
                width,
                height,
                fourcc: rng.pick(&[FOURCC_ARGB8888, FOURCC_XRGB8888, FOURCC_ABGR8888, FOURCC_XBGR8888]),
                role,
                storage,
                plane_count,
                color: rng.pick(ColorSpace::ALL),
                alpha: rng.pick(AlphaMode::ALL),
                planes,
            })
        }
        Kind::BufferRemove => {
            Msg::BufferRemove(BufferRemove { target: rng.nonzero(), buffer_id: 1 + rng.below(1000) as u32 })
        }
        Kind::Frame => {
            let role = if rng.bool() { Role::Content } else { Role::Popup };
            let (content_width, content_height) = (dim(rng), dim(rng));
            let damage =
                (0..rng.below(MAX_DAMAGE as u64 + 1)).map(|_| rect_in(rng, content_width, content_height)).collect();
            Msg::Frame(Frame {
                target: rng.nonzero(),
                frame_id: rng.nonzero(),
                document_generation: rng.next(),
                navigation_generation: rng.next(),
                begin_frame_seq: rng.next(),
                input_seq: rng.next(),
                paint_time_ns: rng.next(),
                send_time_ns: rng.next(),
                identity: rng.next() as u32,
                buffer_id: 1 + rng.below(1000) as u32,
                config_seq: rng.next() as u32,
                role,
                flags: rng.below(4) as u8,
                content_width,
                content_height,
                logical_width: dim(rng),
                logical_height: dim(rng),
                scale_120: rng.range(MIN_SCALE_120 as i64, MAX_SCALE_120 as i64) as u32,
                popup_x: if role == Role::Popup { rng.range(-8192, 8192) as i32 } else { 0 },
                popup_y: if role == Role::Popup { rng.range(-8192, 8192) as i32 } else { 0 },
                damage,
            })
        }
        Kind::SurfaceHide => Msg::SurfaceHide(SurfaceHide { target: rng.nonzero(), role: Role::Popup }),
        Kind::Cursor => {
            let custom = rng.bool();
            Msg::Cursor(Cursor {
                target: rng.nonzero(),
                document_generation: rng.next(),
                buffer_id: if custom { 1 + rng.below(100) as u32 } else { 0 },
                kind: rng.below(CURSOR_KEYWORDS.len() as u64) as u16,
                hotspot_x: if custom { rng.below(MAX_CURSOR_DIMENSION as u64) as u16 } else { 0 },
                hotspot_y: if custom { rng.below(MAX_CURSOR_DIMENSION as u64) as u16 } else { 0 },
                width: if custom { 1 + rng.below(MAX_CURSOR_DIMENSION as u64) as u16 } else { 0 },
                height: if custom { 1 + rng.below(MAX_CURSOR_DIMENSION as u64) as u16 } else { 0 },
                scale_120: rng.range(120, 960) as u32,
            })
        }
        Kind::TextInput => Msg::TextInput(TextInput {
            target: rng.nonzero(),
            document_generation: rng.next(),
            input_seq: rng.next(),
            caret: Rect {
                x: rng.range(-16384, 16384) as i32,
                y: rng.range(-16384, 16384) as i32,
                width: rng.below(16384) as i32,
                height: rng.below(16384) as i32,
            },
            mode: rng.pick(TextMode::ALL),
            composing: rng.bool(),
        }),
        Kind::InputAck => {
            Msg::InputAck(InputAck { target: rng.nonzero(), input_seq: rng.nonzero(), verdict: rng.pick(Verdict::ALL) })
        }
        Kind::Connected => Msg::Connected(Connected {
            version_major: rng.next() as u16,
            version_minor: rng.next() as u16,
            capabilities: rng.next() & CAPS_MASK,
        }),
        Kind::Release => Msg::Release(Release {
            target: rng.nonzero(),
            frame_id: rng.nonzero(),
            buffer_id: 1 + rng.below(1000) as u32,
            flags: rng.below(2) as u8,
        }),
        Kind::BeginFrame => Msg::BeginFrame(BeginFrame {
            target: rng.nonzero(),
            sequence: rng.nonzero(),
            frame_time_ns: rng.next(),
            interval_ns: rng.range(MIN_TICK_INTERVAL_NS as i64, MAX_TICK_INTERVAL_NS as i64) as u32,
            flags: rng.below(2) as u32,
        }),
        Kind::TargetConfig => Msg::TargetConfig(TargetConfig {
            target: rng.nonzero(),
            config_seq: rng.next() as u32,
            logical_width: dim(rng),
            logical_height: dim(rng),
            scale_120: rng.range(120, 960) as u32,
            color: rng.pick(ColorSpace::ALL),
            flags: rng.below(8) as u8,
            frame_rate: rng.range(1, 240) as u16,
        }),
        Kind::Pointer => {
            let kind = rng.pick(PointerKind::ALL);
            let pressed = matches!(kind, PointerKind::Down | PointerKind::Up);
            Msg::Pointer(Pointer {
                target: rng.nonzero(),
                input_seq: rng.nonzero(),
                document_generation: rng.nonzero(),
                timestamp_ns: rng.next(),
                x_256: coord(rng),
                y_256: coord(rng),
                modifiers: rng.next() as u32 & MODIFIERS_MASK,
                buttons: rng.next() as u16 & BUTTONS_MASK,
                pointer_id: rng.next() as u16,
                pressure: rng.next() as u16,
                kind,
                button: if pressed { rng.pick(&Button::ALL[1..]) } else { Button::None },
                pointer_type: rng.pick(PointerType::ALL),
                click_count: if pressed { 1 + rng.below(3) as u8 } else { 0 },
            })
        }
        Kind::Wheel => Msg::Wheel(Wheel {
            target: rng.nonzero(),
            input_seq: rng.nonzero(),
            document_generation: rng.nonzero(),
            timestamp_ns: rng.next(),
            x_256: coord(rng),
            y_256: coord(rng),
            dx_256: rng.range(-(MAX_WHEEL_256 as i64), MAX_WHEEL_256 as i64) as i32,
            dy_256: rng.range(-(MAX_WHEEL_256 as i64), MAX_WHEEL_256 as i64) as i32,
            modifiers: rng.next() as u32 & MODIFIERS_MASK,
            delta_mode: rng.pick(DeltaMode::ALL),
            phase: rng.pick(Phase::ALL),
            momentum_phase: rng.pick(Phase::ALL),
            precise: rng.bool(),
        }),
        Kind::Key => {
            let kind = rng.pick(KeyKind::ALL);
            Msg::Key(Key {
                target: rng.nonzero(),
                input_seq: rng.nonzero(),
                document_generation: rng.nonzero(),
                timestamp_ns: rng.next(),
                modifiers: rng.next() as u32 & MODIFIERS_MASK,
                code: (rng.pick(&[0u32, 7, 0x0c]) << 16) | rng.below(0x10000) as u32,
                native_code: rng.next() as u32,
                kind,
                text: if kind == KeyKind::Up { vec![] } else { utf16(rng, MAX_KEY_TEXT, true) },
            })
        }
        Kind::Gesture => Msg::Gesture(Gesture {
            target: rng.nonzero(),
            input_seq: rng.nonzero(),
            document_generation: rng.nonzero(),
            timestamp_ns: rng.next(),
            x_256: coord(rng),
            y_256: coord(rng),
            modifiers: rng.next() as u32 & MODIFIERS_MASK,
            magnification_65536: rng.range(-10 * 65536, 10 * 65536) as i32,
            rotation_mdeg: rng.range(-360_000, 360_000) as i32,
            kind: rng.pick(GestureKind::ALL),
            phase: rng.pick(GesturePhase::ALL),
        }),
        Kind::ImeSetComposition => {
            let text = utf16(rng, MAX_IME_TEXT, true);
            let length = text.len() as u16;
            let start = rng.below(length as u64 + 1) as u16;
            let end = start + rng.below((length - start) as u64 + 1) as u16;
            let underlines = if length == 0 {
                vec![]
            } else {
                (0..rng.below(MAX_UNDERLINES as u64 + 1))
                    .map(|_| {
                        let a = rng.below(length as u64) as u16;
                        let b = a + 1 + rng.below((length - a - 1) as u64 + 1) as u16;
                        Underline { start: a, end: b, style: rng.pick(UnderlineStyle::ALL) }
                    })
                    .collect()
            };
            Msg::ImeSetComposition(ImeSetComposition {
                target: rng.nonzero(),
                input_seq: rng.nonzero(),
                document_generation: rng.nonzero(),
                replacement: replacement(rng),
                selection_start: start,
                selection_end: end,
                text,
                underlines,
            })
        }
        Kind::ImeCommit => Msg::ImeCommit(ImeCommit {
            target: rng.nonzero(),
            input_seq: rng.nonzero(),
            document_generation: rng.nonzero(),
            replacement: replacement(rng),
            relative_cursor: rng.range(-65536, 65536) as i32,
            text: utf16(rng, MAX_IME_TEXT, false),
        }),
        Kind::ImeFinish => Msg::ImeFinish(ImeFinish {
            target: rng.nonzero(),
            input_seq: rng.nonzero(),
            document_generation: rng.nonzero(),
            keep_selection: rng.bool(),
        }),
        Kind::ImeCancel => Msg::ImeCancel(ImeCancel {
            target: rng.nonzero(),
            input_seq: rng.nonzero(),
            document_generation: rng.nonzero(),
        }),
        Kind::Drag => Msg::Drag(Drag {
            target: rng.nonzero(),
            input_seq: rng.nonzero(),
            document_generation: rng.nonzero(),
            timestamp_ns: rng.next(),
            x_256: coord(rng),
            y_256: coord(rng),
            modifiers: rng.next() as u32 & MODIFIERS_MASK,
            drag_id: 1 + rng.below(u32::MAX as u64 - 1) as u32,
            kind: rng.pick(DragKind::ALL),
            allowed_ops: rng.below(8) as u8,
        }),
    }
}

/// Structure-aware mutation: bit flips, byte stores, interesting values, truncation,
/// extension, field splices; sometimes the header's body length is fixed up so the
/// mutation reaches the body checks.
pub fn mutate(rng: &mut Rng, bytes: &mut Vec<u8>, other: &[u8]) {
    let rounds = 1 + rng.below(4);
    for _ in 0..rounds {
        match rng.below(9) {
            0 if !bytes.is_empty() => {
                let at = rng.below(bytes.len() as u64) as usize;
                bytes[at] ^= 1 << rng.below(8);
            }
            1 if !bytes.is_empty() => {
                let at = rng.below(bytes.len() as u64) as usize;
                bytes[at] = rng.next() as u8;
            }
            2 if bytes.len() >= 4 => {
                let at = rng.below(bytes.len() as u64 - 3) as usize;
                let value: u32 =
                    rng.pick(&[0, 1, 0xff, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, 8192, 8193, 4096, 960, 961, 119]);
                bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
            }
            3 if !bytes.is_empty() => {
                let cut = rng.below(bytes.len() as u64) as usize;
                bytes.truncate(cut);
            }
            4 => {
                for _ in 0..1 + rng.below(16) {
                    bytes.push(rng.next() as u8);
                }
            }
            5 if !other.is_empty() && !bytes.is_empty() => {
                let at = rng.below(bytes.len() as u64) as usize;
                let from = rng.below(other.len() as u64) as usize;
                let n = (1 + rng.below(16) as usize).min(other.len() - from).min(bytes.len() - at);
                bytes[at..at + n].copy_from_slice(&other[from..from + n]);
            }
            6 if bytes.len() >= 8 => {
                // Kind swap: a valid kind with this body.
                let kind = rng.pick(&Kind::ALL) as u16;
                bytes[4..6].copy_from_slice(&kind.to_le_bytes());
            }
            7 if bytes.len() >= 16 => {
                let at = 16 + rng.below((bytes.len() - 15) as u64) as usize;
                bytes.splice(at.min(bytes.len())..at.min(bytes.len()), (0..8).map(|_| 0u8));
            }
            _ => {}
        }
    }
    if bytes.len() >= 16 && rng.below(3) != 0 {
        let body = (bytes.len() - 16) as u16;
        bytes[6..8].copy_from_slice(&body.to_le_bytes());
    }
}
