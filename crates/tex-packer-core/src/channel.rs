use crate::pixel::{ColorSpace, PixelFormat, PixelView};

/// Semantic role of an atlas texture channel, governing color space, mip filtering,
/// and tangent-space normal rotation safety.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ChannelSemantic {
    /// Standard color data stored in sRGB (e.g. albedo, emissive).
    #[default]
    ColorSrgb,
    /// Non-color linear data (e.g. ORM: Occlusion/Roughness/Metallic, height, mask).
    LinearData,
    /// Tangent-space normal map (`[128, 128, 255, 255]` = flat `+Z`).
    ///
    /// When `swizzle_on_rotate` is `false` (default safe behavior), sprites containing
    /// this channel automatically disable 90° rotation so shader tangent frames stay aligned.
    /// When `true`, 90° CW rotation swizzles `(nx, ny) -> (255 - ny, nx)` during compositing.
    TangentNormal { swizzle_on_rotate: bool },
}

impl ChannelSemantic {
    #[inline]
    pub const fn color_space(self) -> ColorSpace {
        match self {
            Self::ColorSrgb => ColorSpace::Srgb,
            Self::LinearData | Self::TangentNormal { .. } => ColorSpace::Linear,
        }
    }

    #[inline]
    pub const fn forbids_rotation(self) -> bool {
        matches!(
            self,
            Self::TangentNormal {
                swizzle_on_rotate: false
            }
        )
    }

    #[inline]
    pub const fn swizzles_normal_on_rotate(self) -> bool {
        matches!(
            self,
            Self::TangentNormal {
                swizzle_on_rotate: true
            }
        )
    }
}

/// Specification for one output texture channel in a multi-channel atlas.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct ChannelSpec {
    pub name: String,
    pub format: PixelFormat,
    pub semantic: ChannelSemantic,
    /// Default RGBA8 fill used when a sprite omits this optional channel.
    pub default_fill: [u8; 4],
}

impl ChannelSpec {
    pub fn albedo() -> Self {
        Self {
            name: "albedo".into(),
            format: PixelFormat::Rgba8,
            semantic: ChannelSemantic::ColorSrgb,
            default_fill: [0, 0, 0, 0],
        }
    }

    pub fn normal(swizzle_on_rotate: bool) -> Self {
        Self {
            name: "normal".into(),
            format: PixelFormat::Rgba8,
            semantic: ChannelSemantic::TangentNormal { swizzle_on_rotate },
            default_fill: [128, 128, 255, 255],
        }
    }

    pub fn orm() -> Self {
        Self {
            name: "orm".into(),
            format: PixelFormat::Rgba8,
            semantic: ChannelSemantic::LinearData,
            // Default AO=1.0, Roughness=1.0, Metallic=0.0, Alpha=1.0
            default_fill: [255, 255, 0, 255],
        }
    }

    pub fn emissive() -> Self {
        Self {
            name: "emissive".into(),
            format: PixelFormat::Rgba8,
            semantic: ChannelSemantic::ColorSrgb,
            default_fill: [0, 0, 0, 255],
        }
    }

    pub fn mask_r8(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            format: PixelFormat::R8,
            semantic: ChannelSemantic::LinearData,
            default_fill: [0, 0, 0, 255],
        }
    }
}

/// Borrowed logical sprite input supporting single-channel or multi-channel PBR sets.
#[derive(Debug, Clone)]
pub struct SpriteInput<'a> {
    pub key: String,
    /// Named channels `(channel_name, pixel_view)`. The first configured channel (typically `"albedo"`)
    /// serves as the primary channel for alpha trimming and polygon extraction.
    pub channels: Vec<(String, PixelView<'a>)>,
    /// Optional normalized pivot `[0.0..=1.0, 0.0..=1.0]`.
    pub pivot: Option<[f32; 2]>,
    /// Optional 9-slice border insets `[left, top, right, bottom]` in source pixels.
    pub nine_slice: Option<[u32; 4]>,
    /// Optional per-sprite rotation override.
    pub allow_rotation: Option<bool>,
}

impl<'a> SpriteInput<'a> {
    /// Creates a standard single-channel (`"albedo"`) sprite input.
    pub fn single(key: impl Into<String>, pixels: PixelView<'a>) -> Self {
        Self {
            key: key.into(),
            channels: vec![("albedo".into(), pixels)],
            pivot: None,
            nine_slice: None,
            allow_rotation: None,
        }
    }

    /// Creates an empty multi-channel sprite builder; add channels via `.channel(...)`.
    pub fn multi(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            channels: Vec::new(),
            pivot: None,
            nine_slice: None,
            allow_rotation: None,
        }
    }

    pub fn channel(mut self, name: impl Into<String>, pixels: PixelView<'a>) -> Self {
        self.channels.push((name.into(), pixels));
        self
    }

    pub fn pivot(mut self, x: f32, y: f32) -> Self {
        self.pivot = Some([x, y]);
        self
    }

    pub fn nine_slice(mut self, left: u32, top: u32, right: u32, bottom: u32) -> Self {
        self.nine_slice = Some([left, top, right, bottom]);
        self
    }

    pub fn allow_rotation(mut self, allow: bool) -> Self {
        self.allow_rotation = Some(allow);
        self
    }
}
