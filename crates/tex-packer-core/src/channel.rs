//! Named material channels for a shared sprite layout. Supply the first configured
//! channel for every sprite. Other channels may use [`ChannelSpec::default_fill`].

use crate::pixel::{ColorSpace, PixelFormat, PixelView};

/// How 90° clockwise atlas rotation handles tangent-space normal maps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum NormalRotation {
    /// Safest default: forbid rotating sprites that contain this normal channel.
    #[default]
    Disallow,
    /// Rotate 90° CW and swizzle `(nx, ny) -> (-ny, +nx)` around center `128`
    /// (DirectX / WebGPU / Unreal `+Y down` tangent space, for shaders deriving TBN from UVs).
    SwizzleDirectX,
    /// Rotate 90° CW and swizzle `(nx, ny) -> (+ny, -nx)` around center `128`
    /// (OpenGL / Blender / Godot `+Y up` tangent space, for shaders deriving TBN from UVs).
    SwizzleOpenGl,
    /// Allow 90° CW rotation without altering normal values (for 2D / HD-2D billboard sprites
    /// using a fixed upright geometric tangent frame independent of atlas UV rotation).
    Preserve,
}

/// Semantic role of an atlas texture channel, governing color space, mip filtering,
/// and tangent-space normal rotation safety.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub enum ChannelSemantic {
    /// Standard color data stored in sRGB (e.g. albedo, emissive).
    #[default]
    ColorSrgb,
    /// Non-color linear data (e.g. ORM: Occlusion/Roughness/Metallic, height, mask).
    LinearData,
    /// Tangent-space normal map (`[128, 128, 255, 255]` = flat `+Z`).
    TangentNormal {
        /// Policy for a clockwise quarter turn of the shared sprite placement.
        #[cfg_attr(feature = "serde", serde(default))]
        rotation: NormalRotation,
    },
}

impl ChannelSemantic {
    /// Returns sRGB for color and linear sampling for data and normals.
    #[inline]
    pub const fn color_space(self) -> ColorSpace {
        match self {
            Self::ColorSrgb => ColorSpace::Srgb,
            Self::LinearData | Self::TangentNormal { .. } => ColorSpace::Linear,
        }
    }

    /// Returns whether this channel requires upright placement.
    #[inline]
    pub const fn forbids_rotation(self) -> bool {
        matches!(
            self,
            Self::TangentNormal {
                rotation: NormalRotation::Disallow
            }
        )
    }

    /// Returns the tangent-space policy, or `None` for color and data channels.
    #[inline]
    pub const fn normal_rotation(self) -> Option<NormalRotation> {
        match self {
            Self::TangentNormal { rotation } => Some(rotation),
            Self::ColorSrgb | Self::LinearData => None,
        }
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
    /// Unique channel name used to match input views and published textures.
    pub name: String,
    /// Pixel representation used when rendering this channel.
    pub format: PixelFormat,
    /// Interpretation used for filtering, color space and normal rotation.
    pub semantic: ChannelSemantic,
    /// Default RGBA8 fill used when a sprite omits this optional channel.
    pub default_fill: [u8; 4],
}

impl ChannelSpec {
    /// Creates the default sRGB RGBA8 `albedo` channel with transparent black fill.
    pub fn albedo() -> Self {
        Self {
            name: "albedo".into(),
            format: PixelFormat::Rgba8,
            semantic: ChannelSemantic::ColorSrgb,
            default_fill: [0, 0, 0, 0],
        }
    }

    /// Creates a linear RGBA8 `normal` channel with a flat +Z default.
    pub fn normal(rotation: NormalRotation) -> Self {
        Self {
            name: "normal".into(),
            format: PixelFormat::Rgba8,
            semantic: ChannelSemantic::TangentNormal { rotation },
            default_fill: [128, 128, 255, 255],
        }
    }

    /// Packs occlusion, roughness and metallic into linear RGB, defaulting to `(1, 1, 0)`.
    pub fn orm() -> Self {
        Self {
            name: "orm".into(),
            format: PixelFormat::Rgba8,
            semantic: ChannelSemantic::LinearData,
            // Default AO=1.0, Roughness=1.0, Metallic=0.0, Alpha=1.0
            default_fill: [255, 255, 0, 255],
        }
    }

    /// Creates an sRGB RGBA8 `emissive` channel with opaque black fill.
    pub fn emissive() -> Self {
        Self {
            name: "emissive".into(),
            format: PixelFormat::Rgba8,
            semantic: ChannelSemantic::ColorSrgb,
            default_fill: [0, 0, 0, 255],
        }
    }

    /// Creates a named linear R8 mask with zero coverage by default.
    pub fn mask_r8(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            format: PixelFormat::R8,
            semantic: ChannelSemantic::LinearData,
            default_fill: [0, 0, 0, 255],
        }
    }

    /// 16-bit single-channel height/displacement map (`R16`, linear).
    pub fn height_r16(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            format: PixelFormat::R16,
            semantic: ChannelSemantic::LinearData,
            default_fill: [0, 0, 0, 255],
        }
    }

    /// 16-bit float linear HDR emissive map (`Rgba16F`, supports `> 1.0` bloom intensity).
    pub fn emissive_hdr() -> Self {
        Self {
            name: "emissive".into(),
            format: PixelFormat::Rgba16F,
            semantic: ChannelSemantic::LinearData,
            default_fill: [0, 0, 0, 255],
        }
    }
}

/// Borrowed logical sprite input supporting single-channel or multi-channel PBR sets.
#[derive(Debug, Clone)]
pub struct SpriteInput<'a> {
    /// Nonempty logical name used for atlas lookup and duplicate detection.
    pub key: String,
    /// Named channels `(channel_name, pixel_view)`. The first configured channel (typically `"albedo"`)
    /// serves as the primary channel for alpha trimming, masking, and polygon extraction.
    pub channels: Vec<(String, PixelView<'a>)>,
    /// Optional normalized pivot `[0.0..=1.0, 0.0..=1.0]`.
    pub pivot: Option<[f32; 2]>,
    /// Optional 9-slice border insets `[left, top, right, bottom]` in source pixels.
    pub nine_slice: Option<[u32; 4]>,
    /// Optional per-sprite rotation override.
    pub allow_rotation: Option<bool>,
    /// Optional co-page affinity group (all sprites sharing `Some(group)` are guaranteed to be
    /// placed on the same atlas page, e.g. Flipbook animation frames).
    pub page_group: Option<u32>,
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
            page_group: None,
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
            page_group: None,
        }
    }

    /// Adds a named view. All supplied channels must have matching pixel dimensions.
    pub fn channel(mut self, name: impl Into<String>, pixels: PixelView<'a>) -> Self {
        self.channels.push((name.into(), pixels));
        self
    }

    /// Sets the pivot in normalized coordinates of the original untrimmed canvas.
    pub fn pivot(mut self, x: f32, y: f32) -> Self {
        self.pivot = Some([x, y]);
        self
    }

    /// Sets stretchable border insets in original source pixels.
    pub fn nine_slice(mut self, left: u32, top: u32, right: u32, bottom: u32) -> Self {
        self.nine_slice = Some([left, top, right, bottom]);
        self
    }

    /// Allows a quarter turn only when the layout and supplied channels also permit it.
    pub fn allow_rotation(mut self, allow: bool) -> Self {
        self.allow_rotation = Some(allow);
        self
    }

    /// Requires this sprite to share a page with others in the same affinity group.
    pub fn page_group(mut self, group: u32) -> Self {
        self.page_group = Some(group);
        self
    }
}
