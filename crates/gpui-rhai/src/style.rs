use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, OnceLock};

use crate::{BackgroundFill, LayeredGradient, PaintColor};
use rhai::{
    Array, CustomType, Dynamic, Engine, EvalAltResult, FLOAT, FuncRegistration, INT,
    ImmutableString, Map, Position, TypeBuilder,
};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "unit", content = "value", rename_all = "snake_case")]
pub enum Length {
    Pixels(f64),
    Rems(f64),
    Relative(f64),
    /// A named token resolved against the active theme and the inherited
    /// environment during native rendering.
    Token(crate::token::LengthToken),
}

impl<'de> Deserialize<'de> for Length {
    fn deserialize<Deserializer>(deserializer: Deserializer) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "unit", content = "value", rename_all = "snake_case")]
        enum Repr {
            Pixels(f64),
            Rems(f64),
            Relative(f64),
            Token(TokenRepr),
        }

        #[derive(Deserialize)]
        struct TokenRepr {
            path: String,
            #[serde(default = "unit_scale")]
            scale: f64,
            #[serde(default = "reading_scale_enabled")]
            reading_scale: bool,
        }

        const fn unit_scale() -> f64 {
            1.0
        }
        const fn reading_scale_enabled() -> bool {
            true
        }

        match Repr::deserialize(deserializer)? {
            Repr::Pixels(value) => Self::pixels(value),
            Repr::Rems(value) => Self::rems(value),
            Repr::Relative(value) => Self::relative(value),
            Repr::Token(token) => Self::token(&token.path)
                .and_then(|length| length.scaled(token.scale))
                .map(|length| {
                    if token.reading_scale {
                        length
                    } else {
                        length.without_reading_scale()
                    }
                }),
        }
        .map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AutoLength;

/// Signed character-cluster spacing. Em is resolved at the declaring node's
/// final font size and then inherited as a computed pixel value.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "unit", content = "value", rename_all = "snake_case")]
pub enum LetterSpacing {
    Pixels(f64),
    Em(f64),
}

impl<'de> Deserialize<'de> for LetterSpacing {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "unit", content = "value", rename_all = "snake_case")]
        enum Repr {
            Pixels(f64),
            Em(f64),
        }
        match Repr::deserialize(deserializer)? {
            Repr::Pixels(value) => Self::pixels(value),
            Repr::Em(value) => Self::em(value),
        }
        .map_err(serde::de::Error::custom)
    }
}

impl LetterSpacing {
    /// # Errors
    /// Rejects non-finite values and values not representable by GPUI.
    pub fn pixels(value: f64) -> Result<Self, StyleValueError> {
        validate_signed(value).map_err(|_| StyleValueError::InvalidLetterSpacing(value))?;
        Ok(Self::Pixels(value))
    }

    /// # Errors
    /// Rejects non-finite values and values not representable by GPUI.
    pub fn em(value: f64) -> Result<Self, StyleValueError> {
        validate_signed(value).map_err(|_| StyleValueError::InvalidLetterSpacing(value))?;
        Ok(Self::Em(value))
    }
}

impl CustomType for AutoLength {
    fn build(mut builder: TypeBuilder<Self>) {
        builder.with_name("AutoLength");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "unit", content = "value", rename_all = "snake_case")]
pub enum SignedLength {
    Pixels(f64),
    Rems(f64),
    Relative(f64),
}

impl<'de> Deserialize<'de> for SignedLength {
    fn deserialize<Deserializer>(deserializer: Deserializer) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "unit", content = "value", rename_all = "snake_case")]
        enum Repr {
            Pixels(f64),
            Rems(f64),
            Relative(f64),
        }

        match Repr::deserialize(deserializer)? {
            Repr::Pixels(value) => Self::pixels(value),
            Repr::Rems(value) => Self::rems(value),
            Repr::Relative(value) => Self::relative(value),
        }
        .map_err(serde::de::Error::custom)
    }
}

impl SignedLength {
    /// Create a finite signed pixel layout offset.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError`] for non-finite or unrepresentable values.
    pub fn pixels(value: f64) -> Result<Self, LengthError> {
        validate_signed(value).map(|()| Self::Pixels(value))
    }

    /// Create a finite signed rem layout offset.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError`] for non-finite or unrepresentable values.
    pub fn rems(value: f64) -> Result<Self, LengthError> {
        validate_signed(value).map(|()| Self::Rems(value))
    }

    /// Create a bounded signed parent-relative layout offset.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError`] outside -10 through 10 parent lengths.
    pub fn relative(value: f64) -> Result<Self, LengthError> {
        if value.is_finite() && (-10.0..=10.0).contains(&value) {
            Ok(Self::Relative(value))
        } else {
            Err(LengthError::InvalidSignedRelative(value))
        }
    }
}

impl CustomType for SignedLength {
    fn build(mut builder: TypeBuilder<Self>) {
        builder.with_name("SignedLength");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum LayoutLength {
    Definite(Length),
    Signed(SignedLength),
    Auto,
}

impl From<Length> for LayoutLength {
    fn from(value: Length) -> Self {
        Self::Definite(value)
    }
}

impl From<SignedLength> for LayoutLength {
    fn from(value: SignedLength) -> Self {
        Self::Signed(value)
    }
}

impl Length {
    /// Create a finite, non-negative pixel length.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError`] for negative or non-finite values.
    pub fn pixels(value: f64) -> Result<Self, LengthError> {
        validate_non_negative(value).map(|()| Self::Pixels(value))
    }

    /// Create a finite, non-negative rem length.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError`] for negative or non-finite values.
    pub fn rems(value: f64) -> Result<Self, LengthError> {
        validate_non_negative(value).map(|()| Self::Rems(value))
    }

    /// Create a finite relative fraction.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError`] unless `value` is between zero and one.
    pub fn relative(value: f64) -> Result<Self, LengthError> {
        if value.is_finite() && (0.0..=1.0).contains(&value) {
            Ok(Self::Relative(value))
        } else {
            Err(LengthError::InvalidRelative(value))
        }
    }

    /// Reference a named length token such as `metrics.row`.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError::InvalidToken`] for a malformed path.
    pub fn token(path: &str) -> Result<Self, LengthError> {
        crate::token::LengthToken::new(path)
            .map(Self::Token)
            .map_err(|error| LengthError::InvalidToken(error.to_string()))
    }

    /// Reference a spacing token: `theme_spacing("sm")` is `spacing.sm`.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError::InvalidToken`] for a malformed name.
    pub fn theme_spacing(value: &str) -> Result<Self, LengthError> {
        Self::token(&format!("spacing.{value}"))
    }

    /// Reference a radius token: `theme_radius("md")` is `radius.md`.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError::InvalidToken`] for a malformed name.
    pub fn theme_radius(value: &str) -> Result<Self, LengthError> {
        Self::token(&format!("radius.{value}"))
    }

    /// Multiply a length by a non-negative factor. Tokens keep the factor and
    /// apply it after resolution.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError`] for negative or non-finite factors and results.
    pub fn scaled(self, factor: f64) -> Result<Self, LengthError> {
        match self {
            Self::Pixels(value) => Self::pixels(value * factor),
            Self::Rems(value) => Self::rems(value * factor),
            Self::Relative(value) => Self::relative(value * factor),
            Self::Token(token) => token
                .scaled(factor)
                .map(Self::Token)
                .map_err(|error| LengthError::InvalidToken(error.to_string())),
        }
    }

    #[must_use]
    pub const fn is_theme_token(self) -> bool {
        matches!(self, Self::Token(_))
    }

    /// Preserve the late-bound token and its density/size variants, without
    /// applying reading scale. Literal lengths already have this behavior.
    #[must_use]
    pub const fn without_reading_scale(self) -> Self {
        match self {
            Self::Token(token) => Self::Token(token.without_reading_scale()),
            literal => literal,
        }
    }

    /// Revalidate a deserialized length.
    ///
    /// # Errors
    ///
    /// Returns [`LengthError`] when the stored value is outside its unit's
    /// allowed range.
    pub fn validate(self) -> Result<(), LengthError> {
        match self {
            Self::Pixels(value) | Self::Rems(value) => validate_non_negative(value),
            Self::Relative(value) => Self::relative(value).map(|_| ()),
            Self::Token(_) => Ok(()),
        }
    }
}

impl CustomType for Length {
    fn build(mut builder: TypeBuilder<Self>) {
        builder.with_name("Length");
    }
}

#[derive(Clone, Debug, Error, PartialEq)]
pub enum LengthError {
    #[error("length must be finite and non-negative, got {0}")]
    InvalidLength(f64),
    #[error("relative length must be finite and between 0 and 1, got {0}")]
    InvalidRelative(f64),
    #[error("signed relative length must be finite and between -10 and 10, got {0}")]
    InvalidSignedRelative(f64),
    #[error("invalid length token: {0}")]
    InvalidToken(String),
}

fn validate_signed(value: f64) -> Result<(), LengthError> {
    if value.is_finite() && value.abs() <= f64::from(f32::MAX) {
        Ok(())
    } else {
        Err(LengthError::InvalidLength(value))
    }
}

pub(crate) fn thousandths(value: f64) -> Result<u16, StyleValueError> {
    if value.is_finite() && (0.0..=1.0).contains(&value) {
        Ok(bounded_u16(value * 1000.0))
    } else {
        Err(StyleValueError::InvalidColorFactor(value))
    }
}

/// Round a value already validated to lie within `0..=u16::MAX`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn bounded_u16(value: f64) -> u16 {
    value.round().clamp(0.0, f64::from(u16::MAX)) as u16
}

/// Round a color channel value into `0..=255`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn channel_byte(value: f64) -> u32 {
    value.round().clamp(0.0, 255.0) as u32
}

fn validate_non_negative(value: f64) -> Result<(), LengthError> {
    if value.is_finite() && value >= 0.0 && value <= f64::from(f32::MAX) {
        Ok(())
    } else {
        Err(LengthError::InvalidLength(value))
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct Rgba8(u32);

impl Rgba8 {
    pub(crate) fn from_native_color(color: gpui::Hsla) -> Self {
        let color = color.to_rgb();
        Self(
            (channel_byte(f64::from(color.r) * 255.0) << 24)
                | (channel_byte(f64::from(color.g) * 255.0) << 16)
                | (channel_byte(f64::from(color.b) * 255.0) << 8)
                | channel_byte(f64::from(color.a) * 255.0),
        )
    }
    #[must_use]
    pub const fn from_rgba_hex(value: u32) -> Self {
        Self(value)
    }

    fn channel(self, shift: u32) -> f64 {
        f64::from(((self.0 >> shift) & 0xff) as u8)
    }

    /// Interpolate every channel, including alpha, toward `other`.
    #[must_use]
    pub fn mix(self, other: Self, weight: f64) -> Self {
        let weight = weight.clamp(0.0, 1.0);
        let channel = |shift| {
            let value = self.channel(shift) * (1.0 - weight) + other.channel(shift) * weight;
            channel_byte(value) << shift
        };
        Self(channel(24) | channel(16) | channel(8) | channel(0))
    }

    /// Interpolate encoded sRGB in premultiplied alpha and return straight RGBA.
    /// Color in a transparent endpoint contributes no visible RGB.
    #[must_use]
    pub fn mix_premultiplied(self, other: Self, weight: f64) -> Self {
        let weight = weight.clamp(0.0, 1.0);
        let a = self.channel(0) * (1.0 - weight);
        let b = other.channel(0) * weight;
        let alpha = a + b;
        if alpha == 0.0 {
            return Self(0);
        }
        let channel = |shift| {
            channel_byte((self.channel(shift) * a + other.channel(shift) * b) / alpha) << shift
        };
        Self(channel(24) | channel(16) | channel(8) | channel_byte(alpha))
    }

    /// Multiply the alpha channel by `factor`.
    #[must_use]
    pub fn with_alpha_factor(self, factor: f64) -> Self {
        let alpha = channel_byte(self.channel(0) * factor.clamp(0.0, 1.0));
        Self((self.0 & 0xffff_ff00) | alpha)
    }

    /// Source-over composition in encoded sRGB, returning straight RGBA.
    /// This computes a color value; it does not isolate a rendered group.
    #[must_use]
    pub fn over(self, background: Self) -> Self {
        let foreground_alpha = self.channel(0) / 255.0;
        let background_alpha = background.channel(0) / 255.0 * (1.0 - foreground_alpha);
        let alpha = foreground_alpha + background_alpha;
        if alpha == 0.0 {
            return Self(0);
        }
        let channel = |shift| {
            channel_byte(
                (self.channel(shift) * foreground_alpha
                    + background.channel(shift) * background_alpha)
                    / alpha,
            ) << shift
        };
        Self(channel(24) | channel(16) | channel(8) | channel_byte(alpha * 255.0))
    }

    /// WCAG relative luminance of the color channels (alpha ignored).
    #[must_use]
    pub fn relative_luminance(self) -> f64 {
        let channel = |shift| {
            let encoded = self.channel(shift) / 255.0;
            if encoded <= 0.04045 {
                encoded / 12.92
            } else {
                ((encoded + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(24) + 0.7152 * channel(16) + 0.0722 * channel(8)
    }

    /// WCAG contrast ratio between two colors (alpha ignored).
    #[must_use]
    pub fn contrast_ratio(self, other: Self) -> f64 {
        let left = self.relative_luminance();
        let right = other.relative_luminance();
        (left.max(right) + 0.05) / (left.min(right) + 0.05)
    }

    /// Move toward `toward` in small steps until the contrast against
    /// `background` reaches `ratio`; returns `toward` if no step does.
    /// Like [`Self::contrast_ratio`], this compares RGB channels. Composite
    /// translucent inputs onto their known backing with [`Self::over`] first.
    #[must_use]
    pub fn readable(self, toward: Self, background: Self, ratio: f64) -> Self {
        if self.contrast_ratio(background) >= ratio {
            return self;
        }
        for step in 1..=64 {
            let candidate = self.mix(toward, f64::from(step) / 64.0);
            if candidate.contrast_ratio(background) >= ratio {
                return candidate;
            }
        }
        toward
    }

    #[must_use]
    pub const fn from_rgb_hex(value: u32) -> Self {
        Self((value << 8) | 0xff)
    }

    #[must_use]
    pub const fn as_rgba_hex(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", content = "value", rename_all = "snake_case")]
pub enum ColorValue {
    Literal(Rgba8),
    Token(String),
    /// `base` moved toward `other` by `weight` thousandths, per channel.
    Mix {
        base: Box<ColorValue>,
        other: Box<ColorValue>,
        weight: u16,
    },
    /// Encoded-sRGB interpolation of premultiplied color and alpha.
    PremultipliedMix {
        base: Box<ColorValue>,
        other: Box<ColorValue>,
        weight: u16,
    },
    /// `color` with its alpha multiplied by `alpha` thousandths.
    Alpha {
        color: Box<ColorValue>,
        alpha: u16,
    },
    /// Encoded-sRGB source-over composition; token leaves remain late-bound.
    Over {
        foreground: Box<ColorValue>,
        background: Box<ColorValue>,
    },
    /// `color` moved toward `toward` only as far as needed to reach `ratio`
    /// hundredths of contrast against `background`.
    Readable {
        color: Box<ColorValue>,
        toward: Box<ColorValue>,
        background: Box<ColorValue>,
        ratio: u16,
    },
    /// Choose between light-mode and dark-mode color expressions.
    ByMode {
        light: Box<ColorValue>,
        dark: Box<ColorValue>,
    },
}

impl CustomType for ColorValue {
    fn build(mut builder: TypeBuilder<Self>) {
        builder.with_name("ColorValue");
    }
}

impl ColorValue {
    /// Reference a theme color token: a palette name such as `accent` or a
    /// `namespace.name` path such as `text.danger`.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError::InvalidColorToken`] for a malformed path.
    /// Whether the token exists is decided by the active theme at render time.
    pub fn token(path: &str) -> Result<Self, StyleValueError> {
        if crate::token::valid_token_segment(path)
            || crate::token::validate_token_path(path).is_ok()
        {
            Ok(Self::Token(path.to_owned()))
        } else {
            Err(StyleValueError::InvalidColorToken(path.to_owned()))
        }
    }

    /// Resolve the expression, asking `lookup` for token leaves.
    pub fn resolve_with(&self, lookup: &mut dyn FnMut(&str) -> Option<Rgba8>) -> Option<Rgba8> {
        self.resolve_with_mode(crate::ThemeMode::Light, lookup)
    }

    /// Resolve the expression for a specific theme color mode (`light` or `dark`).
    pub fn resolve_with_mode(
        &self,
        mode: crate::ThemeMode,
        lookup: &mut dyn FnMut(&str) -> Option<Rgba8>,
    ) -> Option<Rgba8> {
        match self {
            Self::Literal(color) => Some(*color),
            Self::Token(token) => lookup(token),
            Self::Mix {
                base,
                other,
                weight,
            } => {
                let base = base.resolve_with_mode(mode, lookup)?;
                let other = other.resolve_with_mode(mode, lookup)?;
                Some(base.mix(other, f64::from(*weight) / 1000.0))
            }
            Self::PremultipliedMix {
                base,
                other,
                weight,
            } => Some(base.resolve_with_mode(mode, lookup)?.mix_premultiplied(
                other.resolve_with_mode(mode, lookup)?,
                f64::from(*weight) / 1000.0,
            )),
            Self::Alpha { color, alpha } => color
                .resolve_with_mode(mode, lookup)
                .map(|color| color.with_alpha_factor(f64::from(*alpha) / 1000.0)),
            Self::Over {
                foreground,
                background,
            } => Some(
                foreground
                    .resolve_with_mode(mode, lookup)?
                    .over(background.resolve_with_mode(mode, lookup)?),
            ),
            Self::Readable {
                color,
                toward,
                background,
                ratio,
            } => {
                let color = color.resolve_with_mode(mode, lookup)?;
                let toward = toward.resolve_with_mode(mode, lookup)?;
                let background = background.resolve_with_mode(mode, lookup)?;
                Some(color.readable(toward, background, f64::from(*ratio) / 100.0))
            }
            Self::ByMode { light, dark } => match mode {
                crate::ThemeMode::Light => light.resolve_with_mode(mode, lookup),
                crate::ThemeMode::Dark => dark.resolve_with_mode(mode, lookup),
            },
        }
    }

    /// Choose one color expression for light themes and another for dark themes.
    #[must_use]
    pub fn by_mode(light: Self, dark: Self) -> Self {
        Self::ByMode {
            light: Box::new(light),
            dark: Box::new(dark),
        }
    }

    /// Move toward `other` by `weight` (0 to 1).
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError::InvalidColorFactor`] outside 0 to 1.
    pub fn mix(self, other: Self, weight: f64) -> Result<Self, StyleValueError> {
        Ok(Self::Mix {
            base: Box::new(self),
            other: Box::new(other),
            weight: thousandths(weight)?,
        })
    }

    /// Interpolate toward `other` in premultiplied sRGB without resolving tokens.
    ///
    /// # Errors
    /// Returns [`StyleValueError::InvalidColorFactor`] outside 0 to 1.
    pub fn mix_premultiplied(self, other: Self, weight: f64) -> Result<Self, StyleValueError> {
        Ok(Self::PremultipliedMix {
            base: Box::new(self),
            other: Box::new(other),
            weight: thousandths(weight)?,
        })
    }

    /// Multiply alpha by `alpha` (0 to 1).
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError::InvalidColorFactor`] outside 0 to 1.
    pub fn alpha(self, alpha: f64) -> Result<Self, StyleValueError> {
        Ok(Self::Alpha {
            color: Box::new(self),
            alpha: thousandths(alpha)?,
        })
    }

    /// Source-over composition without resolving theme-token leaves early.
    #[must_use]
    pub fn over(self, background: Self) -> Self {
        Self::Over {
            foreground: Box::new(self),
            background: Box::new(background),
        }
    }

    /// Adjust toward `toward` until the contrast against `background`
    /// reaches `ratio` (1 to 21).
    /// The calculation compares RGB, not uncomposited alpha; use [`Self::over`]
    /// for translucent surfaces with a known backing.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError::InvalidContrastRatio`] outside 1 to 21.
    pub fn readable(
        self,
        toward: Self,
        background: Self,
        ratio: f64,
    ) -> Result<Self, StyleValueError> {
        if !ratio.is_finite() || !(1.0..=21.0).contains(&ratio) {
            return Err(StyleValueError::InvalidContrastRatio(ratio));
        }
        Ok(Self::Readable {
            color: Box::new(self),
            toward: Box::new(toward),
            background: Box::new(background),
            ratio: bounded_u16(ratio * 100.0),
        })
    }

    /// Parse a strict, bounded color literal shared by Style and Canvas.
    ///
    /// Supported forms are `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, the CSS
    /// basic named colors plus `transparent`, comma-separated `rgb/rgba`, and
    /// `hsl/hsla` with percentage saturation/lightness, and comma-form `hwb`
    /// with percentage whiteness/blackness plus optional alpha.
    ///
    /// # Errors
    ///
    /// Returns [`ColorParseError`] for malformed syntax or out-of-range channels.
    pub fn parse(value: &str) -> Result<Self, ColorParseError> {
        let value = value.trim().to_ascii_lowercase();
        if value.is_empty() || value.len() > 256 {
            return Err(ColorParseError::Invalid(value));
        }
        if let Some(color) = parse_named_color(&value) {
            return Ok(Self::Literal(color));
        }
        if let Some(hex) = value.strip_prefix('#') {
            return parse_hex_color(hex).map(Self::Literal);
        }
        if value.starts_with("rgb(") || value.starts_with("rgba(") {
            return parse_rgb_function(&value).map(Self::Literal);
        }
        if value.starts_with("hsl(") || value.starts_with("hsla(") {
            return parse_hsl_function(&value).map(Self::Literal);
        }
        if value.starts_with("hwb(") {
            return parse_hwb_function(&value).map(Self::Literal);
        }
        Err(ColorParseError::Invalid(value))
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ColorParseError {
    #[error("invalid or unsupported color literal `{0}`")]
    Invalid(String),
    #[error("color channel `{0}` is outside its allowed range")]
    Channel(String),
}

fn parse_named_color(value: &str) -> Option<Rgba8> {
    let rgba = match value {
        "transparent" => 0x0000_0000,
        "black" => 0x0000_00ff,
        "silver" => 0xc0c0_c0ff,
        "gray" | "grey" => 0x8080_80ff,
        "white" => 0xffff_ffff,
        "maroon" => 0x8000_00ff,
        "red" => 0xff00_00ff,
        "purple" => 0x8000_80ff,
        "fuchsia" | "magenta" => 0xff00_ffff,
        "green" => 0x0080_00ff,
        "lime" => 0x00ff_00ff,
        "olive" => 0x8080_00ff,
        "yellow" => 0xffff_00ff,
        "navy" => 0x0000_80ff,
        "blue" => 0x0000_ffff,
        "teal" => 0x0080_80ff,
        "aqua" | "cyan" => 0x00ff_ffff,
        _ => return None,
    };
    Some(Rgba8::from_rgba_hex(rgba))
}

fn parse_hex_color(value: &str) -> Result<Rgba8, ColorParseError> {
    let expanded = match value.len() {
        3 | 4 => value
            .chars()
            .flat_map(|character| [character, character])
            .collect::<String>(),
        6 | 8 => value.to_owned(),
        _ => return Err(ColorParseError::Invalid(format!("#{value}"))),
    };
    let parsed = u32::from_str_radix(&expanded, 16)
        .map_err(|_| ColorParseError::Invalid(format!("#{value}")))?;
    Ok(if expanded.len() == 6 {
        Rgba8::from_rgb_hex(parsed)
    } else {
        Rgba8::from_rgba_hex(parsed)
    })
}

fn function_parts<'a>(value: &'a str, name: &str) -> Result<Vec<&'a str>, ColorParseError> {
    let body = value
        .strip_prefix(name)
        .and_then(|value| value.strip_prefix('('))
        .and_then(|value| value.strip_suffix(')'))
        .ok_or_else(|| ColorParseError::Invalid(value.to_owned()))?;
    let parts = body.split(',').map(str::trim).collect::<Vec<_>>();
    if parts.iter().any(|part| part.is_empty()) {
        Err(ColorParseError::Invalid(value.to_owned()))
    } else {
        Ok(parts)
    }
}

fn parse_rgb_function(value: &str) -> Result<Rgba8, ColorParseError> {
    let (name, expected) = if value.starts_with("rgba(") {
        ("rgba", 4)
    } else {
        ("rgb", 3)
    };
    let parts = function_parts(value, name)?;
    if parts.len() != expected {
        return Err(ColorParseError::Invalid(value.to_owned()));
    }
    let red = parse_byte(parts[0])?;
    let green = parse_byte(parts[1])?;
    let blue = parse_byte(parts[2])?;
    let alpha = if expected == 4 {
        parse_alpha(parts[3])?
    } else {
        u8::MAX
    };
    Ok(rgba_channels(red, green, blue, alpha))
}

fn parse_hsl_function(value: &str) -> Result<Rgba8, ColorParseError> {
    let (name, expected) = if value.starts_with("hsla(") {
        ("hsla", 4)
    } else {
        ("hsl", 3)
    };
    let parts = function_parts(value, name)?;
    if parts.len() != expected {
        return Err(ColorParseError::Invalid(value.to_owned()));
    }
    let hue = parse_finite(parts[0])?.rem_euclid(360.0) / 360.0;
    let saturation = parse_percent(parts[1])?;
    let lightness = parse_percent(parts[2])?;
    let alpha = if expected == 4 {
        parse_alpha(parts[3])?
    } else {
        u8::MAX
    };
    let (red, green, blue) = hsl_to_rgb(hue, saturation, lightness);
    Ok(rgba_channels(red, green, blue, alpha))
}

fn parse_hwb_function(value: &str) -> Result<Rgba8, ColorParseError> {
    let parts = function_parts(value, "hwb")?;
    if !(3..=4).contains(&parts.len()) {
        return Err(ColorParseError::Invalid(value.to_owned()));
    }
    let hue = parse_finite(parts[0])?.rem_euclid(360.0) / 360.0;
    let whiteness = parse_percent(parts[1])?;
    let blackness = parse_percent(parts[2])?;
    let alpha = parts
        .get(3)
        .map_or(Ok(u8::MAX), |alpha| parse_alpha(alpha))?;
    let (red, green, blue) = hwb_to_rgb(hue, whiteness, blackness);
    Ok(rgba_channels(red, green, blue, alpha))
}

fn parse_byte(value: &str) -> Result<u8, ColorParseError> {
    value
        .parse::<u16>()
        .ok()
        .and_then(|value| u8::try_from(value).ok())
        .ok_or_else(|| ColorParseError::Channel(value.to_owned()))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn parse_alpha(value: &str) -> Result<u8, ColorParseError> {
    let alpha = if value.ends_with('%') {
        parse_percent(value)?
    } else {
        let value = parse_finite(value)?;
        if !(0.0..=1.0).contains(&value) {
            return Err(ColorParseError::Channel(value.to_string()));
        }
        value
    };
    Ok((alpha * 255.0).round() as u8)
}

fn parse_percent(value: &str) -> Result<f64, ColorParseError> {
    let number = value
        .strip_suffix('%')
        .ok_or_else(|| ColorParseError::Channel(value.to_owned()))?;
    let number = parse_finite(number)?;
    if (0.0..=100.0).contains(&number) {
        Ok(number / 100.0)
    } else {
        Err(ColorParseError::Channel(value.to_owned()))
    }
}

fn parse_finite(value: &str) -> Result<f64, ColorParseError> {
    value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .ok_or_else(|| ColorParseError::Channel(value.to_owned()))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn hsl_to_rgb(hue: f64, saturation: f64, lightness: f64) -> (u8, u8, u8) {
    let channel = |offset: f64| {
        let k = (offset + hue * 12.0).rem_euclid(12.0);
        let a = saturation * lightness.min(1.0 - lightness);
        let value = lightness - a * (-1.0_f64).max((k - 3.0).min(9.0 - k).min(1.0));
        (value * 255.0).round() as u8
    };
    (channel(0.0), channel(8.0), channel(4.0))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn hwb_to_rgb(hue: f64, whiteness: f64, blackness: f64) -> (u8, u8, u8) {
    let total = whiteness + blackness;
    if total >= 1.0 {
        let gray = (whiteness / total * 255.0).round() as u8;
        return (gray, gray, gray);
    }
    let (red, green, blue) = hsl_to_rgb(hue, 1.0, 0.5);
    let convert = |channel: u8| {
        (f64::from(channel) / 255.0 * (1.0 - total) + whiteness)
            .mul_add(255.0, 0.0)
            .round() as u8
    };
    (convert(red), convert(green), convert(blue))
}

fn rgba_channels(red: u8, green: u8, blue: u8, alpha: u8) -> Rgba8 {
    Rgba8::from_rgba_hex(
        u32::from(red) << 24 | u32::from(green) << 16 | u32::from(blue) << 8 | u32::from(alpha),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlexDirection {
    Row,
    Column,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowMode {
    Visible,
    Hidden,
    Scroll,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionMode {
    Relative,
    Absolute,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    Start,
    Center,
    End,
    Stretch,
    /// Cross-axis alignment of a row's text children on one baseline: each text
    /// child's first baseline sits on the baseline of the row's own text style.
    /// Other children align to the start. Only `items_baseline` sets it.
    Baseline,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Justify {
    Start,
    Center,
    End,
    Between,
    Around,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    Block,
    Flex,
    Grid,
    None,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlexWrapMode {
    NoWrap,
    Wrap,
    WrapReverse,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAlignMode {
    Start,
    Center,
    End,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhiteSpaceMode {
    Normal,
    NoWrap,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontSlant {
    Normal,
    Italic,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BorderLineStyle {
    Solid,
    Dashed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorKind {
    Default,
    Pointer,
    Text,
    Move,
    Crosshair,
    NotAllowed,
    ResizeHorizontal,
    ResizeVertical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitTestBehavior {
    Block,
    BlockExceptScroll,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ShadowSpec {
    pub x: f64,
    pub y: f64,
    pub blur: f64,
    pub spread: f64,
    pub color: PaintColor,
    /// Paint inside the box without consuming layout space.
    #[serde(default)]
    pub inset: bool,
}

impl<'de> Deserialize<'de> for ShadowSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Repr {
            x: f64,
            y: f64,
            blur: f64,
            spread: f64,
            color: PaintColor,
            #[serde(default)]
            inset: bool,
        }
        let value = Repr::deserialize(deserializer)?;
        Self::new(value.x, value.y, value.blur, value.spread, value.color)
            .map(|shadow| shadow.with_inset(value.inset))
            .map_err(serde::de::Error::custom)
    }
}

impl ShadowSpec {
    /// Create one validated box shadow.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] for non-finite/unrepresentable values or
    /// negative blur. Spread is signed, as in CSS and both GPUI backends.
    pub fn new(
        x: f64,
        y: f64,
        blur: f64,
        spread: f64,
        color: impl Into<PaintColor>,
    ) -> Result<Self, StyleValueError> {
        if !x.is_finite()
            || !y.is_finite()
            || x.abs() > f64::from(f32::MAX)
            || y.abs() > f64::from(f32::MAX)
            || !blur.is_finite()
            || blur < 0.0
            || blur > f64::from(f32::MAX)
            || !spread.is_finite()
            || spread.abs() > f64::from(f32::MAX)
        {
            return Err(StyleValueError::InvalidShadow);
        }
        Ok(Self {
            x,
            y,
            blur,
            spread,
            color: color.into(),
            inset: false,
        })
    }

    #[must_use]
    pub const fn with_inset(mut self, inset: bool) -> Self {
        self.inset = inset;
        self
    }
}

impl CustomType for ShadowSpec {
    fn build(mut builder: TypeBuilder<Self>) {
        builder.with_name("ShadowSpec");
    }
}

/// A focus-indicator outline, inside or outside the node's border box. It does not
/// consume layout space, affect hit testing, or fill the gap to the node.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FocusRingSpec {
    pub width: Length,
    pub offset: LayoutLength,
    pub color: ColorValue,
}

impl FocusRingSpec {
    /// Pixel/rem lengths and deferred theme tokens are accepted; percentages
    /// do not define a focus-ring thickness or offset.
    ///
    /// # Errors
    /// Returns [`StyleValueError::InvalidFocusRing`] for invalid/relative lengths.
    pub fn new(
        width: Length,
        offset: impl Into<LayoutLength>,
        color: ColorValue,
    ) -> Result<Self, StyleValueError> {
        let offset = offset.into();
        let valid_offset = match offset {
            LayoutLength::Definite(length) => {
                length.validate().is_ok() && !matches!(length, Length::Relative(_))
            }
            LayoutLength::Signed(SignedLength::Pixels(value) | SignedLength::Rems(value)) => {
                validate_signed(value).is_ok()
            }
            LayoutLength::Auto | LayoutLength::Signed(SignedLength::Relative(_)) => false,
        };
        if width.validate().is_err() || matches!(width, Length::Relative(_)) || !valid_offset {
            return Err(StyleValueError::InvalidFocusRing);
        }
        Ok(Self {
            width,
            offset,
            color,
        })
    }
}

impl<'de> Deserialize<'de> for FocusRingSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Repr {
            width: Length,
            offset: LayoutLength,
            color: ColorValue,
        }
        let value = Repr::deserialize(deserializer)?;
        Self::new(value.width, value.offset, value.color).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinearGradientSpec {
    pub angle_degrees: f64,
    pub from: ColorValue,
    pub to: ColorValue,
}

impl LinearGradientSpec {
    /// Create a two-stop gradient with a normalized finite angle.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] for a non-finite angle.
    pub fn new(
        angle_degrees: f64,
        from: ColorValue,
        to: ColorValue,
    ) -> Result<Self, StyleValueError> {
        if !angle_degrees.is_finite() {
            return Err(StyleValueError::InvalidGradientAngle);
        }
        Ok(Self {
            angle_degrees: angle_degrees.rem_euclid(360.0),
            from,
            to,
        })
    }
}

impl CustomType for LinearGradientSpec {
    fn build(mut builder: TypeBuilder<Self>) {
        builder.with_name("LinearGradientSpec");
    }
}

#[derive(Clone, Debug, Error, PartialEq)]
pub enum StyleValueError {
    #[error("overflow priority must be in 0..=65535, got {0}")]
    InvalidOverflowPriority(i64),
    #[error(
        "automatic grid widths require 1 <= minimum <= preferred <= maximum <= 1000000, all finite"
    )]
    InvalidAutoGrid,
    #[error("aspect ratio must be finite, positive and representable by GPUI, got {0}")]
    InvalidAspectRatio(f64),
    #[error("shadow values must be finite and representable; blur must be non-negative")]
    InvalidShadow,
    #[error(
        "focus ring width must be a non-negative pixel/rem length or theme token; offset may also be signed pixels/rems, never auto or relative"
    )]
    InvalidFocusRing,
    #[error("grid cell line indices must be in 1..=32767")]
    InvalidGridCell,
    #[error("a shadow stack may contain at most 32 layers")]
    TooManyShadows,
    #[error("gradient angle must be finite")]
    InvalidGradientAngle,
    #[error("opacity must be finite and between zero and one, got {0}")]
    InvalidOpacity(f64),
    #[error("blur must be a finite standard deviation in 0..=64 logical pixels, got {0}")]
    InvalidBlurSigma(f64),
    #[error("foreground grayscale must be finite and in 0..=1, got {0}")]
    InvalidForegroundGrayscale(f64),
    #[error(
        "bottom fade stops must satisfy 0 <= start < end <= 1 and be distinct in native precision"
    )]
    InvalidBottomFade,
    #[error("edge fade distances must be zero or within 1/256..=4096 logical pixels")]
    InvalidEdgeFade,
    #[error("glyph sweep needs a finite half width in 0.01..=0.5 and phase in 0..=1")]
    InvalidGlyphSweep,
    #[error("glyph ink sweep travel must be finite and in 1 + twice the half width ..= 3")]
    InvalidGlyphInkTravel,
    #[error("paint reveal needs a finite radius in 0..=512px and progress in 0..=1")]
    InvalidPaintReveal,
    #[error(
        "invalid element transform: angles must be finite, skew in -89..=89, scale zero or magnitude 1e-6..=16, and origin fractions in -16..=16"
    )]
    InvalidElementTransform,
    #[error("translation must be finite, got {0}")]
    InvalidTranslation(f64),
    #[error("flex grow weight must be finite, positive, and representable by GPUI, got {0}")]
    InvalidFlexGrowWeight(f64),
    #[error("flex shrink weight must be finite and within 0..=1000, got {0}")]
    InvalidFlexShrinkWeight(f64),
    #[error("underline width must be finite and within 0..=16px, got {0}")]
    InvalidUnderlineWidth(f64),
    #[error("underline offset must be finite and within -16..=32px, got {0}")]
    InvalidUnderlineOffset(f64),
    #[error("underline hover requires an explicit underline paint and a duration of 0–60000ms")]
    InvalidUnderlineHover,
    #[error("font weight must be between 1 and 1000, got {0}")]
    InvalidFontWeight(i64),
    #[error("letter spacing must be finite and representable by GPUI, got {0}")]
    InvalidLetterSpacing(f64),
    #[error("font family must be a non-empty string no longer than 256 bytes")]
    InvalidFontFamily,
    #[error("font fallback list must contain 1-16 unique non-empty family names")]
    InvalidFontFallbacks,
    #[error("typography role `{0}` must be a snake_case name")]
    InvalidTypographyRole(String),
    #[error("color token `{0}` must be `name` or `namespace.name` with snake_case segments")]
    InvalidColorToken(String),
    #[error("color factor must be finite and between zero and one, got {0}")]
    InvalidColorFactor(f64),
    #[error("contrast ratio must be finite and between 1 and 21, got {0}")]
    InvalidContrastRatio(f64),
    #[error("OpenType feature tag must be four ASCII alphanumeric characters")]
    InvalidFontFeatureTag,
    #[error("OpenType feature value must be between 0 and 65535, got {0}")]
    InvalidFontFeatureValue(i64),
    #[error("line clamp must be between 1 and 10000, got {0}")]
    InvalidLineClamp(i64),
    #[error("grid count/span must be between 1 and 1024, got {0}")]
    InvalidGridValue(i64),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EdgeLengths {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<Length>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<Length>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bottom: Option<Length>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<Length>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<Length>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<Length>,
}

impl EdgeLengths {
    #[must_use]
    pub fn all(value: Length) -> Self {
        Self {
            top: Some(value),
            right: Some(value),
            bottom: Some(value),
            left: Some(value),
            start: None,
            end: None,
        }
    }

    #[must_use]
    pub fn horizontal(value: Length) -> Self {
        Self {
            right: Some(value),
            left: Some(value),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn vertical(value: Length) -> Self {
        Self {
            top: Some(value),
            bottom: Some(value),
            ..Self::default()
        }
    }

    fn merge(&mut self, overlay: &Self) {
        // Every physical edge set, as by `padding(x)`: the logical edges go too,
        // as they do in a chain.
        if overlay.top.is_some()
            && overlay.right.is_some()
            && overlay.bottom.is_some()
            && overlay.left.is_some()
        {
            self.start = None;
            self.end = None;
        }
        merge_option(&mut self.top, overlay.top);
        merge_option(&mut self.right, overlay.right);
        merge_option(&mut self.bottom, overlay.bottom);
        merge_option(&mut self.left, overlay.left);
        merge_option(&mut self.start, overlay.start);
        merge_option(&mut self.end, overlay.end);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LayoutEdgeLengths {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<LayoutLength>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<LayoutLength>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bottom: Option<LayoutLength>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<LayoutLength>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<LayoutLength>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<LayoutLength>,
}

impl LayoutEdgeLengths {
    #[must_use]
    pub fn all(value: LayoutLength) -> Self {
        Self {
            top: Some(value),
            right: Some(value),
            bottom: Some(value),
            left: Some(value),
            start: None,
            end: None,
        }
    }

    #[must_use]
    pub fn horizontal(value: LayoutLength) -> Self {
        Self {
            right: Some(value),
            left: Some(value),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn vertical(value: LayoutLength) -> Self {
        Self {
            top: Some(value),
            bottom: Some(value),
            ..Self::default()
        }
    }

    fn merge(&mut self, overlay: &Self) {
        // Every physical edge set, as by `padding(x)`: the logical edges go too,
        // as they do in a chain.
        if overlay.top.is_some()
            && overlay.right.is_some()
            && overlay.bottom.is_some()
            && overlay.left.is_some()
        {
            self.start = None;
            self.end = None;
        }
        merge_option(&mut self.top, overlay.top);
        merge_option(&mut self.right, overlay.right);
        merge_option(&mut self.bottom, overlay.bottom);
        merge_option(&mut self.left, overlay.left);
        merge_option(&mut self.start, overlay.start);
        merge_option(&mut self.end, overlay.end);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CornerLengths {
    pub top_left: Option<Length>,
    pub top_right: Option<Length>,
    pub bottom_right: Option<Length>,
    pub bottom_left: Option<Length>,
    /// Both corners on the logical inline start; overrides the matching
    /// physical corners (left in LTR, right in RTL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<Length>,
    /// Both corners on the logical inline end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<Length>,
}

impl CornerLengths {
    #[must_use]
    pub fn all(value: Length) -> Self {
        Self {
            top_left: Some(value),
            top_right: Some(value),
            bottom_right: Some(value),
            bottom_left: Some(value),
            start: None,
            end: None,
        }
    }

    fn merge(&mut self, overlay: &Self) {
        // Every physical corner set, as by `radius(x)`: the logical corners go
        // too, as they do in a chain.
        if overlay.top_left.is_some()
            && overlay.top_right.is_some()
            && overlay.bottom_right.is_some()
            && overlay.bottom_left.is_some()
        {
            self.start = None;
            self.end = None;
        }
        merge_option(&mut self.top_left, overlay.top_left);
        merge_option(&mut self.top_right, overlay.top_right);
        merge_option(&mut self.bottom_right, overlay.bottom_right);
        merge_option(&mut self.bottom_left, overlay.bottom_left);
        merge_option(&mut self.start, overlay.start);
        merge_option(&mut self.end, overlay.end);
    }
}

/// Optional intrinsic-row cells collapse in ascending priority; required cells never do.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowPriority {
    Required,
    Optional(u16),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LayoutConstraints {
    #[serde(
        default,
        deserialize_with = "deserialize_flex_shrink_weight",
        skip_serializing_if = "Option::is_none"
    )]
    pub flex_shrink_weight: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow_row: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow_priority: Option<OverflowPriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_x: Option<Length>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_y: Option<Length>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_max_content: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_intrinsic_rows: Option<bool>,
    pub auto_grid_columns: Option<crate::AutoGridColumns>,
    #[serde(default, deserialize_with = "deserialize_aspect_ratio")]
    pub aspect_ratio: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_grid_cell")]
    pub grid_cell: Option<(u16, u16)>,
}

/// Physical direction of a pair of border-box alpha ramps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeFadeAxis {
    Horizontal,
    Vertical,
}

/// A paint-only alpha mask anchored to a node's border box. The slot also
/// stores the original one-way bottom fade used by existing recipes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BottomFade {
    Off,
    Linear {
        start: f32,
        end: f32,
    },
    Edges {
        horizontal: bool,
        leading: f32,
        trailing: f32,
    },
    ScrollEdges {
        horizontal: bool,
        leading: f32,
        trailing: f32,
    },
}

impl BottomFade {
    /// Make a mask that fades inward from either or both edges.
    ///
    /// # Errors
    /// Returns `InvalidEdgeFade` for nonfinite or unrepresentable distances.
    pub fn edges(axis: EdgeFadeAxis, leading: f64, trailing: f64) -> Result<Self, StyleValueError> {
        let valid = |distance| distance == 0. || (1. / 256. ..=4096.).contains(&distance);
        if !valid(leading) || !valid(trailing) {
            return Err(StyleValueError::InvalidEdgeFade);
        }
        if leading == 0. && trailing == 0. {
            return Ok(Self::Off);
        }
        Ok(Self::Edges {
            horizontal: axis == EdgeFadeAxis::Horizontal,
            leading: crate::renderer::f64_to_f32(leading),
            trailing: crate::renderer::f64_to_f32(trailing),
        })
    }
    /// Make a viewport mask whose ramps are present only while there is more
    /// content in the matching physical scroll direction.
    ///
    /// # Errors
    /// Returns `InvalidEdgeFade` for nonfinite or unrepresentable distances.
    pub fn scroll_edges(
        axis: EdgeFadeAxis,
        leading: f64,
        trailing: f64,
    ) -> Result<Self, StyleValueError> {
        Self::edges(axis, leading, trailing).map(|fade| match fade {
            Self::Edges {
                horizontal,
                leading,
                trailing,
            } => Self::ScrollEdges {
                horizontal,
                leading,
                trailing,
            },
            other => other,
        })
    }
    /// Make a linear fade using two relative y stops.
    ///
    /// # Errors
    /// Rejects invalid or indistinguishable stops.
    pub fn linear(start: f64, end: f64) -> Result<Self, StyleValueError> {
        let native_start = crate::renderer::f64_to_f32(start);
        let native_end = crate::renderer::f64_to_f32(end);
        if start.is_finite()
            && end.is_finite()
            && start >= 0.
            && end <= 1.
            && start < end
            && native_start < native_end
        {
            Ok(Self::Linear {
                start: native_start,
                end: native_end,
            })
        } else {
            Err(StyleValueError::InvalidBottomFade)
        }
    }

    pub(crate) const fn into_native(self) -> crate::presentation_backend::BottomFade {
        match self {
            Self::Off => crate::presentation_backend::BottomFade::Off,
            Self::Linear { start, end } => {
                crate::presentation_backend::BottomFade::Linear { start, end }
            }
            Self::Edges {
                horizontal,
                leading,
                trailing,
            } => crate::presentation_backend::BottomFade::Edges {
                horizontal,
                leading,
                trailing,
            },
            Self::ScrollEdges {
                horizontal,
                leading,
                trailing,
            } => crate::presentation_backend::BottomFade::ScrollEdges {
                horizontal,
                leading,
                trailing,
            },
        }
    }
}

fn deserialize_bottom_fade<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<BottomFade>, D::Error> {
    match Option::<BottomFade>::deserialize(input)? {
        Some(BottomFade::Linear { start, end }) => {
            BottomFade::linear(f64::from(start), f64::from(end))
                .map(Some)
                .map_err(serde::de::Error::custom)
        }
        Some(
            fade @ (BottomFade::Edges {
                horizontal,
                leading,
                trailing,
            }
            | BottomFade::ScrollEdges {
                horizontal,
                leading,
                trailing,
            }),
        ) => (if matches!(fade, BottomFade::ScrollEdges { .. }) {
            BottomFade::scroll_edges
        } else {
            BottomFade::edges
        })(
            if horizontal {
                EdgeFadeAxis::Horizontal
            } else {
                EdgeFadeAxis::Vertical
            },
            f64::from(leading),
            f64::from(trailing),
        )
        .map(Some)
        .map_err(serde::de::Error::custom),
        value => Ok(value),
    }
}

/// A highlight over the coverage of an already-shaped text element.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GlyphSweep {
    /// Clear a lower style layer.
    Off,
    Overlay {
        ink: ColorValue,
        half_width: f64,
        phase: f64,
    },
    Replace {
        ink: ColorValue,
        half_width: f64,
        travel: f64,
        phase: f64,
    },
}

impl GlyphSweep {
    /// Make an overlay sweep. Phase runs from fully left of the text to
    /// fully right; half width is a fraction of measured text width.
    ///
    /// # Errors
    /// Returns `InvalidGlyphSweep` for invalid width or phase.
    pub fn overlay(ink: ColorValue, half_width: f64, phase: f64) -> Result<Self, StyleValueError> {
        if !(0.01..=0.5).contains(&half_width) || !(0.0..=1.0).contains(&phase) {
            return Err(StyleValueError::InvalidGlyphSweep);
        }
        Ok(Self::Overlay {
            ink,
            half_width,
            phase,
        })
    }

    /// Interpolate the existing glyph ink toward `ink`, applying coverage once.
    ///
    /// # Errors
    /// Returns an error for invalid width, phase or travel. Travel must keep
    /// both endpoints fully outside the text.
    pub fn replace(
        ink: ColorValue,
        half_width: f64,
        travel: f64,
        phase: f64,
    ) -> Result<Self, StyleValueError> {
        if !(0.01..=0.5).contains(&half_width) || !(0.0..=1.0).contains(&phase) {
            return Err(StyleValueError::InvalidGlyphSweep);
        }
        if !(1. + 2. * half_width..=3.).contains(&travel) {
            return Err(StyleValueError::InvalidGlyphInkTravel);
        }
        Ok(Self::Replace {
            ink,
            half_width,
            travel,
            phase,
        })
    }

    pub(crate) fn phase_mut(&mut self) -> Option<&mut f64> {
        match self {
            Self::Overlay { phase, .. } | Self::Replace { phase, .. } => Some(phase),
            Self::Off => None,
        }
    }

    pub(crate) fn paint_parameters(&self) -> Option<(&ColorValue, f64, f64, Option<f64>)> {
        match self {
            Self::Overlay {
                ink,
                half_width,
                phase,
            } => Some((ink, *half_width, *phase, None)),
            Self::Replace {
                ink,
                half_width,
                phase,
                travel,
            } => Some((ink, *half_width, *phase, Some(*travel))),
            Self::Off => None,
        }
    }
}

fn deserialize_glyph_sweep<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> Result<Option<GlyphSweep>, D::Error> {
    match Option::<GlyphSweep>::deserialize(value)? {
        Some(GlyphSweep::Overlay {
            ink,
            half_width,
            phase,
        }) => GlyphSweep::overlay(ink, half_width, phase)
            .map(Some)
            .map_err(serde::de::Error::custom),
        Some(GlyphSweep::Replace {
            ink,
            half_width,
            travel,
            phase,
        }) => GlyphSweep::replace(ink, half_width, travel, phase)
            .map(Some)
            .map_err(serde::de::Error::custom),
        other => Ok(other),
    }
}

/// Rounded left-to-right reveal of composed foreground. Paint only.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaintRevealX {
    /// Remove a lower-layer reveal.
    Off,
    FromLeft {
        radius: f32,
        progress: f32,
    },
}

impl PaintRevealX {
    /// Build an authored reveal.
    ///
    /// # Errors
    /// Rejects invalid radius/progress.
    pub fn from_left(radius: f64, progress: f64) -> Result<Self, StyleValueError> {
        if !(0. ..=512.).contains(&radius) || !(0. ..=1.).contains(&progress) {
            return Err(StyleValueError::InvalidPaintReveal);
        }
        Ok(Self::FromLeft {
            radius: crate::renderer::f64_to_f32(radius),
            progress: crate::renderer::f64_to_f32(progress),
        })
    }

    pub(crate) const fn into_native(self) -> crate::presentation_backend::PaintRevealX {
        match self {
            Self::Off => crate::presentation_backend::PaintRevealX::Off,
            Self::FromLeft { radius, progress } => {
                crate::presentation_backend::PaintRevealX::FromLeft { radius, progress }
            }
        }
    }
}

fn deserialize_paint_reveal<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<PaintRevealX>, D::Error> {
    match Option::<PaintRevealX>::deserialize(input)? {
        Some(PaintRevealX::FromLeft { radius, progress }) => {
            PaintRevealX::from_left(f64::from(radius), f64::from(progress))
                .map(Some)
                .map_err(serde::de::Error::custom)
        }
        value => Ok(value),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StyleProperties {
    pub display: Option<DisplayMode>,
    pub direction: Option<FlexDirection>,
    pub flex_wrap: Option<FlexWrapMode>,
    pub align: Option<Align>,
    pub align_self: Option<Align>,
    pub justify: Option<Justify>,
    pub width: Option<LayoutLength>,
    pub height: Option<LayoutLength>,
    pub min_width: Option<LayoutLength>,
    pub max_width: Option<LayoutLength>,
    pub min_height: Option<LayoutLength>,
    pub max_height: Option<LayoutLength>,
    pub gap: Option<Length>,
    /// Explicitly remove a lower-layer text color, restoring parent inheritance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit_text_color: Option<bool>,
    #[serde(default)]
    pub padding: EdgeLengths,
    #[serde(default)]
    pub margin: LayoutEdgeLengths,
    pub background: Option<Box<BackgroundFill>>,
    pub text_color: Option<ColorValue>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_glyph_sweep"
    )]
    pub glyph_sweep: Option<GlyphSweep>,
    pub border_color: Option<PaintColor>,
    pub border_style: Option<BorderLineStyle>,
    #[serde(default)]
    pub border_widths: EdgeLengths,
    #[serde(default)]
    pub radii: CornerLengths,
    pub typography: Option<String>,
    pub font_size: Option<Length>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub letter_spacing: Option<LetterSpacing>,
    pub flex_grow: Option<bool>,
    pub flex_grow_weight: Option<f64>,
    pub flex_shrink: Option<bool>,
    pub flex_basis: Option<LayoutLength>,
    pub grid_columns: Option<u16>,
    /// Optional layout constraints and grid placement stay off the common style's inline
    /// footprint, including its eight pseudo-state copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_constraints: Option<Box<LayoutConstraints>>,
    pub grid_rows: Option<u16>,
    pub column_span: Option<u16>,
    pub row_span: Option<u16>,
    pub clip: Option<bool>,
    pub overflow_x: Option<OverflowMode>,
    pub overflow_y: Option<OverflowMode>,
    pub position: Option<PositionMode>,
    pub top: Option<LayoutLength>,
    pub right: Option<LayoutLength>,
    pub bottom: Option<LayoutLength>,
    pub left: Option<LayoutLength>,
    pub opacity: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolated_opacity: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_bottom_fade"
    )]
    pub bottom_fade: Option<BottomFade>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_paint_reveal"
    )]
    pub paint_reveal_x: Option<PaintRevealX>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_blur_sigma"
    )]
    pub foreground_blur: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_foreground_grayscale"
    )]
    pub foreground_grayscale: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_blur_sigma"
    )]
    pub backdrop_blur: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_element_transform"
    )]
    pub transform: Option<crate::ElementTransform>,
    pub inset_start: Option<LayoutLength>,
    pub inset_end: Option<LayoutLength>,
    pub visible: Option<bool>,
    pub cursor: Option<CursorKind>,
    pub hit_test: Option<HitTestBehavior>,
    pub font_family: Option<String>,
    pub font_fallbacks: Option<Vec<String>>,
    pub font_features: Option<BTreeMap<String, u32>>,
    pub font_weight: Option<u16>,
    pub font_slant: Option<FontSlant>,
    pub line_height: Option<Length>,
    pub text_align: Option<TextAlignMode>,
    pub white_space: Option<WhiteSpaceMode>,
    pub text_ellipsis: Option<bool>,
    pub line_clamp: Option<usize>,
    pub shadows: Option<Vec<ShadowSpec>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_ring: Option<Box<FocusRingSpec>>,
    pub translate_x: Option<f64>,
    pub translate_y: Option<f64>,
}

impl StyleProperties {
    pub(crate) fn overflow_row(&self) -> bool {
        self.layout_constraints
            .as_ref()
            .is_some_and(|layout| layout.overflow_row == Some(true))
            && self.display == Some(DisplayMode::Flex)
            && self.direction == Some(FlexDirection::Row)
            && !matches!(
                self.flex_wrap,
                Some(FlexWrapMode::Wrap | FlexWrapMode::WrapReverse)
            )
            && !matches!(self.align, Some(Align::Baseline | Align::Stretch))
            && self.grid_columns.is_none()
            && self.auto_grid_columns().is_none()
    }

    pub(crate) fn overflow_priority(&self) -> Option<u16> {
        match self
            .layout_constraints
            .as_ref()
            .and_then(|layout| layout.overflow_priority)
        {
            Some(OverflowPriority::Optional(priority)) => Some(priority),
            Some(OverflowPriority::Required) | None => None,
        }
    }
    /// Horizontal inter-item spacing, falling back to the two-axis shorthand.
    #[must_use]
    pub fn gap_x(&self) -> Option<Length> {
        self.layout_constraints
            .as_ref()
            .and_then(|layout| layout.gap_x)
            .or(self.gap)
    }

    /// Vertical inter-item spacing, falling back to the two-axis shorthand.
    #[must_use]
    pub fn gap_y(&self) -> Option<Length> {
        self.layout_constraints
            .as_ref()
            .and_then(|layout| layout.gap_y)
            .or(self.gap)
    }

    pub(crate) fn grid_columns_max_content(&self) -> bool {
        self.layout_constraints
            .as_ref()
            .is_some_and(|layout| layout.grid_max_content == Some(true))
    }

    pub(crate) fn grid_rows_are_intrinsic(&self) -> bool {
        self.layout_constraints
            .as_ref()
            .is_some_and(|layout| layout.grid_intrinsic_rows == Some(true))
    }

    fn clear_intrinsic_grid_rows(&mut self) {
        if let Some(layout) = &mut self.layout_constraints {
            layout.grid_intrinsic_rows = None;
        }
    }
    pub fn auto_grid_columns(&self) -> Option<crate::AutoGridColumns> {
        self.layout_constraints
            .as_deref()
            .and_then(|layout| layout.auto_grid_columns)
    }

    pub fn aspect_ratio(&self) -> Option<f64> {
        self.layout_constraints
            .as_deref()
            .and_then(|layout| layout.aspect_ratio)
    }

    #[must_use]
    pub fn grid_cell(&self) -> Option<(u16, u16)> {
        let layout = self.layout_constraints.as_ref()?;
        layout.grid_cell
    }

    fn constraints_mut(&mut self) -> &mut LayoutConstraints {
        self.layout_constraints.get_or_insert_with(Box::default)
    }

    #[must_use]
    pub fn flex_shrink_weight(&self) -> Option<f64> {
        self.layout_constraints
            .as_deref()
            .and_then(|layout| layout.flex_shrink_weight)
    }

    pub(crate) fn effective_flex_shrink(&self) -> Option<f64> {
        self.flex_shrink_weight().or_else(|| {
            self.flex_shrink
                .map(|enabled| if enabled { 1.0 } else { 0.0 })
        })
    }

    pub(crate) fn set_flex_shrink(&mut self, shrink: Option<bool>) {
        self.flex_shrink = shrink;
        if let Some(layout) = &mut self.layout_constraints {
            layout.flex_shrink_weight = None;
            if **layout == LayoutConstraints::default() {
                self.layout_constraints = None;
            }
        }
    }

    fn merge_flex(&mut self, overlay: &Self) {
        if let Some(weight) = overlay.flex_grow_weight {
            self.flex_grow = None;
            self.flex_grow_weight = Some(weight);
        } else if let Some(grow) = overlay.flex_grow {
            self.flex_grow = Some(grow);
            self.flex_grow_weight = None;
        }
        if let Some(weight) = overlay.flex_shrink_weight() {
            self.flex_shrink = None;
            self.constraints_mut().flex_shrink_weight = Some(weight);
        } else if overlay.flex_shrink.is_some() {
            self.set_flex_shrink(overlay.flex_shrink);
        }
        merge_option(&mut self.flex_basis, overlay.flex_basis);
    }

    fn clear_axis_gaps(&mut self) {
        if let Some(layout) = &mut self.layout_constraints {
            layout.gap_x = None;
            layout.gap_y = None;
            if **layout == LayoutConstraints::default() {
                self.layout_constraints = None;
            }
        }
    }

    fn clear_auto_grid_columns(&mut self) {
        if let Some(layout) = &mut self.layout_constraints {
            layout.auto_grid_columns = None;
        }
    }

    fn merge_gaps(&mut self, overlay: &Self) {
        if let Some(gap) = overlay.gap {
            self.gap = Some(gap);
            self.clear_axis_gaps();
        }
        if let Some(layout) = &overlay.layout_constraints {
            if let Some(gap) = layout.gap_x {
                self.constraints_mut().gap_x = Some(gap);
            }
            if let Some(gap) = layout.gap_y {
                self.constraints_mut().gap_y = Some(gap);
            }
        }
    }

    fn merge_overflow(&mut self, overlay: &Self) {
        if let Some(layout) = &overlay.layout_constraints {
            if let Some(enabled) = layout.overflow_row {
                self.constraints_mut().overflow_row = Some(enabled);
                if enabled {
                    self.grid_columns = None;
                    self.grid_rows = None;
                    self.clear_intrinsic_grid_rows();
                    self.clear_auto_grid_columns();
                    self.constraints_mut().grid_max_content = None;
                }
            }
            if let Some(priority) = layout.overflow_priority {
                self.constraints_mut().overflow_priority = Some(priority);
            }
        }
    }

    pub(crate) fn merge(&mut self, overlay: &Self) {
        merge_option(&mut self.display, overlay.display);
        merge_option(&mut self.direction, overlay.direction);
        merge_option(&mut self.flex_wrap, overlay.flex_wrap);
        merge_option(&mut self.align, overlay.align);
        merge_option(&mut self.align_self, overlay.align_self);
        merge_option(&mut self.justify, overlay.justify);
        merge_option(&mut self.width, overlay.width);
        merge_option(&mut self.height, overlay.height);
        merge_option(&mut self.min_width, overlay.min_width);
        merge_option(&mut self.max_width, overlay.max_width);
        merge_option(&mut self.min_height, overlay.min_height);
        merge_option(&mut self.max_height, overlay.max_height);
        self.merge_gaps(overlay);
        self.padding.merge(&overlay.padding);
        self.margin.merge(&overlay.margin);
        // A background and a gradient replace each other, as their setters do.
        merge_option(&mut self.background, overlay.background.clone());
        if overlay.inherit_text_color == Some(true) {
            self.text_color = None;
            self.inherit_text_color = Some(true);
        } else if let Some(color) = &overlay.text_color {
            self.text_color = Some(color.clone());
            self.inherit_text_color = None;
        }
        merge_option(&mut self.border_color, overlay.border_color.clone());
        merge_option(&mut self.border_style, overlay.border_style);
        self.border_widths.merge(&overlay.border_widths);
        self.radii.merge(&overlay.radii);
        merge_option(&mut self.typography, overlay.typography.clone());
        merge_option(&mut self.font_size, overlay.font_size);
        merge_option(&mut self.letter_spacing, overlay.letter_spacing);
        self.merge_flex(overlay);
        self.merge_overflow(overlay);
        if let Some(columns) = overlay.auto_grid_columns() {
            self.constraints_mut().auto_grid_columns = Some(columns);
            self.grid_columns = None;
            self.constraints_mut().grid_max_content = None;
        } else if let Some(columns) = overlay.grid_columns {
            self.grid_columns = Some(columns);
            self.clear_auto_grid_columns();
            if overlay.grid_columns_max_content() {
                self.constraints_mut().grid_max_content = Some(true);
            } else if let Some(layout) = &mut self.layout_constraints {
                layout.grid_max_content = None;
            }
        } else if overlay.display == Some(DisplayMode::Grid) {
            self.clear_auto_grid_columns();
        }
        if let Some(ratio) = overlay.aspect_ratio() {
            self.constraints_mut().aspect_ratio = Some(ratio);
        }
        if let Some((column, row)) = overlay.grid_cell() {
            self.constraints_mut().grid_cell = Some((column, row));
        }
        if let Some(rows) = overlay.grid_rows {
            self.grid_rows = Some(rows);
            if overlay.grid_rows_are_intrinsic() {
                self.constraints_mut().grid_intrinsic_rows = Some(true);
            } else {
                self.clear_intrinsic_grid_rows();
            }
        }
        merge_option(&mut self.column_span, overlay.column_span);
        merge_option(&mut self.row_span, overlay.row_span);
        merge_option(&mut self.clip, overlay.clip);
        merge_option(&mut self.overflow_x, overlay.overflow_x);
        merge_option(&mut self.overflow_y, overlay.overflow_y);
        merge_option(&mut self.position, overlay.position);
        merge_option(&mut self.top, overlay.top);
        merge_option(&mut self.right, overlay.right);
        merge_option(&mut self.bottom, overlay.bottom);
        merge_option(&mut self.left, overlay.left);
        merge_option(&mut self.inset_start, overlay.inset_start);
        merge_option(&mut self.inset_end, overlay.inset_end);
        merge_option(&mut self.opacity, overlay.opacity);
        merge_option(&mut self.isolated_opacity, overlay.isolated_opacity);
        merge_option(&mut self.bottom_fade, overlay.bottom_fade);
        merge_option(&mut self.paint_reveal_x, overlay.paint_reveal_x);
        merge_option(&mut self.glyph_sweep, overlay.glyph_sweep.clone());
        merge_option(&mut self.foreground_blur, overlay.foreground_blur);
        merge_option(&mut self.foreground_grayscale, overlay.foreground_grayscale);
        merge_option(&mut self.backdrop_blur, overlay.backdrop_blur);
        merge_option(&mut self.transform, overlay.transform);
        merge_option(&mut self.visible, overlay.visible);
        merge_option(&mut self.cursor, overlay.cursor);
        merge_option(&mut self.hit_test, overlay.hit_test);
        merge_option(&mut self.font_family, overlay.font_family.clone());
        merge_option(&mut self.font_fallbacks, overlay.font_fallbacks.clone());
        merge_option(&mut self.font_features, overlay.font_features.clone());
        merge_option(&mut self.font_weight, overlay.font_weight);
        merge_option(&mut self.font_slant, overlay.font_slant);
        merge_option(&mut self.line_height, overlay.line_height);
        merge_option(&mut self.text_align, overlay.text_align);
        merge_option(&mut self.white_space, overlay.white_space);
        merge_option(&mut self.text_ellipsis, overlay.text_ellipsis);
        merge_option(&mut self.line_clamp, overlay.line_clamp);
        merge_option(&mut self.shadows, overlay.shadows.clone());
        merge_option(&mut self.focus_ring, overlay.focus_ring.clone());
        merge_option(&mut self.translate_x, overlay.translate_x);
        merge_option(&mut self.translate_y, overlay.translate_y);
    }
}

fn merge_option<T>(base: &mut Option<T>, overlay: Option<T>) {
    if overlay.is_some() {
        *base = overlay;
    }
}

/// Underlying style storage held copy-on-write inside [`Style`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StyleData {
    #[serde(default)]
    pub base: StyleProperties,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hover: Option<Box<StyleProperties>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<Box<StyleProperties>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<Box<StyleProperties>>,
    /// Applies while the nearest focusable ancestor-or-self that declares a
    /// `focus` style has keyboard focus (a `tab_stop(false)` node passes
    /// ownership to its ancestors). Lets the mark of a compound control show
    /// focus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_focus: Option<Box<StyleProperties>>,
    /// Paint (background, border, text color, opacity) that applies while the
    /// nearest ancestor declaring a `hover` style is hovered: a row's close
    /// button or actions that show when the pointer is over the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_hover: Option<Box<StyleProperties>>,
    /// Applies while the node or any descendant has keyboard focus, such as
    /// the frame of a field group around a native input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_within: Option<Box<StyleProperties>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<Box<StyleProperties>>,
}

fn empty_style_data() -> &'static Arc<StyleData> {
    static EMPTY: OnceLock<Arc<StyleData>> = OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(StyleData::default()))
}

/// Shared copy-on-write style recipe passed through Rhai and retained UI nodes.
#[derive(Clone)]
pub struct Style(Arc<StyleData>);

impl Default for Style {
    fn default() -> Self {
        Self(Arc::clone(empty_style_data()))
    }
}

impl std::fmt::Debug for Style {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl PartialEq for Style {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl Deref for Style {
    type Target = StyleData;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Style {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

impl Serialize for Style {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.as_ref().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Style {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let data = StyleData::deserialize(deserializer)?;
        if data == *empty_style_data().as_ref() {
            Ok(Self::default())
        } else {
            Ok(Self(Arc::new(data)))
        }
    }
}

impl Style {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_default_empty(&self) -> bool {
        Arc::ptr_eq(&self.0, empty_style_data())
    }

    #[cfg(test)]
    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[must_use]
    pub fn merged(mut self, overlay: &Self) -> Self {
        if overlay.is_default_empty() {
            return self;
        }
        if self.is_default_empty() {
            return overlay.clone();
        }
        self.merge_in_place(overlay);
        self
    }

    pub(crate) fn merge_in_place(&mut self, overlay: &Self) {
        if overlay.is_default_empty() {
            return;
        }
        if self.is_default_empty() {
            *self = overlay.clone();
            return;
        }
        let target = Arc::make_mut(&mut self.0);
        target.base.merge(&overlay.base);
        merge_pseudo(&mut target.hover, overlay.hover.as_deref());
        merge_pseudo(&mut target.active, overlay.active.as_deref());
        merge_pseudo(&mut target.focus, overlay.focus.as_deref());
        merge_pseudo(&mut target.group_focus, overlay.group_focus.as_deref());
        merge_pseudo(&mut target.group_hover, overlay.group_hover.as_deref());
        merge_pseudo(&mut target.focus_within, overlay.focus_within.as_deref());
        merge_pseudo(&mut target.disabled, overlay.disabled.as_deref());
    }

    #[must_use]
    pub fn resolve(&self, state: &InteractionState) -> StyleProperties {
        let mut resolved = self.base.clone();
        if state.contains(PseudoState::Hovered)
            && let Some(hover) = &self.hover
        {
            resolved.merge(hover);
        }
        if state.contains(PseudoState::Active)
            && let Some(active) = &self.active
        {
            resolved.merge(active);
        }
        if state.contains(PseudoState::Focused)
            && let Some(focus) = &self.focus
        {
            resolved.merge(focus);
        }
        if state.contains(PseudoState::GroupFocused)
            && let Some(focus) = &self.group_focus
        {
            resolved.merge(focus);
        }
        if state.contains(PseudoState::FocusWithin)
            && let Some(focus) = &self.focus_within
        {
            resolved.merge(focus);
        }
        if state.contains(PseudoState::Disabled)
            && let Some(disabled) = &self.disabled
        {
            resolved.merge(disabled);
        }
        if resolved.inherit_text_color == Some(true) {
            resolved.text_color = None;
        }
        resolved
    }

    #[must_use]
    pub fn width(mut self, value: Length) -> Self {
        self.base.width = Some(value.into());
        self
    }

    #[must_use]
    pub fn height(mut self, value: Length) -> Self {
        self.base.height = Some(value.into());
        self
    }

    #[must_use]
    pub fn min_width(mut self, value: Length) -> Self {
        self.base.min_width = Some(value.into());
        self
    }

    #[must_use]
    pub fn min_height(mut self, value: Length) -> Self {
        self.base.min_height = Some(value.into());
        self
    }

    #[must_use]
    pub fn max_height(mut self, value: Length) -> Self {
        self.base.max_height = Some(value.into());
        self
    }

    #[must_use]
    pub fn max_width(mut self, value: Length) -> Self {
        self.base.max_width = Some(value.into());
        self
    }

    #[must_use]
    pub fn gap(mut self, value: Length) -> Self {
        self.base.gap = Some(value);
        self.base.clear_axis_gaps();
        self
    }

    /// Set only horizontal (column) spacing, regardless of flex direction or RTL.
    #[must_use]
    pub fn gap_x(mut self, value: Length) -> Self {
        self.base.constraints_mut().gap_x = Some(value);
        self
    }

    /// Set only vertical (row) spacing, including between wrapped flex lines.
    #[must_use]
    pub fn gap_y(mut self, value: Length) -> Self {
        self.base.constraints_mut().gap_y = Some(value);
        self
    }

    #[must_use]
    pub fn padding(mut self, value: Length) -> Self {
        self.base.padding = EdgeLengths::all(value);
        self
    }

    #[must_use]
    pub fn padding_x(mut self, value: Length) -> Self {
        self.base.padding.merge(&EdgeLengths::horizontal(value));
        self
    }

    #[must_use]
    pub fn padding_y(mut self, value: Length) -> Self {
        self.base.padding.merge(&EdgeLengths::vertical(value));
        self
    }

    #[must_use]
    pub fn padding_top(mut self, value: Length) -> Self {
        self.base.padding.top = Some(value);
        self
    }

    #[must_use]
    pub fn padding_right(mut self, value: Length) -> Self {
        self.base.padding.right = Some(value);
        self
    }

    #[must_use]
    pub fn padding_bottom(mut self, value: Length) -> Self {
        self.base.padding.bottom = Some(value);
        self
    }

    #[must_use]
    pub fn padding_left(mut self, value: Length) -> Self {
        self.base.padding.left = Some(value);
        self
    }

    #[must_use]
    pub fn margin(mut self, value: Length) -> Self {
        self.base.margin = LayoutEdgeLengths::all(value.into());
        self
    }

    #[must_use]
    pub fn margin_x(mut self, value: Length) -> Self {
        self.base
            .margin
            .merge(&LayoutEdgeLengths::horizontal(value.into()));
        self
    }

    #[must_use]
    pub fn margin_y(mut self, value: Length) -> Self {
        self.base
            .margin
            .merge(&LayoutEdgeLengths::vertical(value.into()));
        self
    }

    #[must_use]
    pub fn margin_top(mut self, value: Length) -> Self {
        self.base.margin.top = Some(value.into());
        self
    }

    #[must_use]
    pub fn margin_right(mut self, value: Length) -> Self {
        self.base.margin.right = Some(value.into());
        self
    }

    #[must_use]
    pub fn margin_bottom(mut self, value: Length) -> Self {
        self.base.margin.bottom = Some(value.into());
        self
    }

    #[must_use]
    pub fn margin_left(mut self, value: Length) -> Self {
        self.base.margin.left = Some(value.into());
        self
    }

    #[must_use]
    pub fn padding_start(mut self, value: Length) -> Self {
        self.base.padding.start = Some(value);
        self
    }

    #[must_use]
    pub fn padding_end(mut self, value: Length) -> Self {
        self.base.padding.end = Some(value);
        self
    }

    #[must_use]
    pub fn margin_start(mut self, value: Length) -> Self {
        self.base.margin.start = Some(value.into());
        self
    }

    #[must_use]
    pub fn margin_end(mut self, value: Length) -> Self {
        self.base.margin.end = Some(value.into());
        self
    }

    #[must_use]
    pub fn background(mut self, value: impl Into<PaintColor>) -> Self {
        self.base.background = Some(Box::new(BackgroundFill::Solid(value.into())));
        self
    }

    #[must_use]
    pub fn text_color(mut self, value: ColorValue) -> Self {
        self.base.text_color = Some(value);
        self.base.inherit_text_color = None;
        self
    }

    /// Remove a lower-layer color so this node inherits its parent's text color.
    #[must_use]
    pub fn inherit_text_color(mut self) -> Self {
        self.base.text_color = None;
        self.base.inherit_text_color = Some(true);
        self
    }

    #[must_use]
    pub fn radius(mut self, value: Length) -> Self {
        self.base.radii = CornerLengths::all(value);
        self
    }

    /// Round both corners on the logical inline start (the first item of a
    /// joined group); they mirror in RTL.
    #[must_use]
    pub fn radius_start(mut self, value: Length) -> Self {
        self.base.radii.start = Some(value);
        self
    }

    /// Round both corners on the logical inline end.
    #[must_use]
    pub fn radius_end(mut self, value: Length) -> Self {
        self.base.radii.end = Some(value);
        self
    }

    #[must_use]
    pub fn radius_top_left(mut self, value: Length) -> Self {
        self.base.radii.top_left = Some(value);
        self
    }

    #[must_use]
    pub fn radius_top_right(mut self, value: Length) -> Self {
        self.base.radii.top_right = Some(value);
        self
    }

    #[must_use]
    pub fn radius_bottom_right(mut self, value: Length) -> Self {
        self.base.radii.bottom_right = Some(value);
        self
    }

    #[must_use]
    pub fn radius_bottom_left(mut self, value: Length) -> Self {
        self.base.radii.bottom_left = Some(value);
        self
    }

    #[must_use]
    pub fn border(mut self, value: Length) -> Self {
        self.base.border_widths = EdgeLengths::all(value);
        self
    }

    #[must_use]
    pub fn border_top(mut self, value: Length) -> Self {
        self.base.border_widths.top = Some(value);
        self
    }

    #[must_use]
    pub fn border_right(mut self, value: Length) -> Self {
        self.base.border_widths.right = Some(value);
        self
    }

    #[must_use]
    pub fn border_bottom(mut self, value: Length) -> Self {
        self.base.border_widths.bottom = Some(value);
        self
    }

    #[must_use]
    pub fn border_left(mut self, value: Length) -> Self {
        self.base.border_widths.left = Some(value);
        self
    }

    #[must_use]
    pub fn border_start(mut self, value: Length) -> Self {
        self.base.border_widths.start = Some(value);
        self
    }

    #[must_use]
    pub fn border_end(mut self, value: Length) -> Self {
        self.base.border_widths.end = Some(value);
        self
    }

    #[must_use]
    pub fn border_color(mut self, value: impl Into<PaintColor>) -> Self {
        self.base.border_color = Some(value.into());
        self
    }

    #[must_use]
    pub fn border_solid(mut self) -> Self {
        self.base.border_style = Some(BorderLineStyle::Solid);
        self
    }

    #[must_use]
    pub fn border_dashed(mut self) -> Self {
        self.base.border_style = Some(BorderLineStyle::Dashed);
        self
    }

    #[must_use]
    pub fn font_size(mut self, value: Length) -> Self {
        self.base.font_size = Some(value);
        self
    }

    #[must_use]
    pub fn block(mut self) -> Self {
        self.base.display = Some(DisplayMode::Block);
        self
    }

    #[must_use]
    pub fn grid(mut self) -> Self {
        self.base.clear_auto_grid_columns();
        self.base.display = Some(DisplayMode::Grid);
        self
    }

    #[must_use]
    pub fn hidden(mut self) -> Self {
        self.base.display = Some(DisplayMode::None);
        self
    }

    #[must_use]
    pub fn flex_row(mut self) -> Self {
        self.base.display = Some(DisplayMode::Flex);
        self.base.direction = Some(FlexDirection::Row);
        self
    }

    /// An intrinsic one-line row: optional cells are omitted from native
    /// presentation when they do not fit. Keeps the full intrinsic line height.
    /// Grid, wrapped, baseline and stretching layouts take precedence.
    #[must_use]
    pub fn overflow_row(mut self, enabled: bool) -> Self {
        if enabled {
            self = self
                .flex_row()
                .flex_wrap(FlexWrapMode::NoWrap)
                .items_center();
            self.base.grid_columns = None;
            self.base.grid_rows = None;
            self.base.clear_intrinsic_grid_rows();
            self.base.min_width = Some(Length::Pixels(0.0).into());
            self.base.clear_auto_grid_columns();
            self.base.constraints_mut().grid_max_content = None;
        }
        self.base.constraints_mut().overflow_row = Some(enabled);
        self
    }

    /// Mark a direct, layout-bearing child of an overflow row as optional.
    /// Lower priorities collapse first; equal priorities collapse together.
    ///
    /// # Errors
    /// Returns [`StyleValueError::InvalidOverflowPriority`] outside 0..=65535.
    pub fn overflow_priority(mut self, priority: i64) -> Result<Self, StyleValueError> {
        let priority = u16::try_from(priority)
            .map_err(|_| StyleValueError::InvalidOverflowPriority(priority))?;
        self.base.constraints_mut().overflow_priority = Some(OverflowPriority::Optional(priority));
        Ok(self)
    }

    /// Clear a lower-layer optional priority; the cell must remain visible.
    #[must_use]
    pub fn overflow_required(mut self) -> Self {
        self.base.constraints_mut().overflow_priority = Some(OverflowPriority::Required);
        self
    }

    #[must_use]
    pub fn flex_col(mut self) -> Self {
        self.base.display = Some(DisplayMode::Flex);
        self.base.direction = Some(FlexDirection::Column);
        self
    }

    #[must_use]
    pub fn items_center(mut self) -> Self {
        self.base.align = Some(Align::Center);
        self
    }

    #[must_use]
    pub fn items_start(mut self) -> Self {
        self.base.align = Some(Align::Start);
        self
    }

    #[must_use]
    pub fn items_end(mut self) -> Self {
        self.base.align = Some(Align::End);
        self
    }

    /// Aligns a row's text children on the baseline of the row's own text style,
    /// as text in one line is set; other children align to the start.
    #[must_use]
    pub fn items_baseline(mut self) -> Self {
        self.base.align = Some(Align::Baseline);
        self
    }

    #[must_use]
    pub fn self_start(mut self) -> Self {
        self.base.align_self = Some(Align::Start);
        self
    }

    #[must_use]
    pub fn self_center(mut self) -> Self {
        self.base.align_self = Some(Align::Center);
        self
    }

    #[must_use]
    pub fn self_end(mut self) -> Self {
        self.base.align_self = Some(Align::End);
        self
    }

    #[must_use]
    pub fn self_stretch(mut self) -> Self {
        self.base.align_self = Some(Align::Stretch);
        self
    }

    #[must_use]
    pub fn justify_center(mut self) -> Self {
        self.base.justify = Some(Justify::Center);
        self
    }

    #[must_use]
    pub fn justify_start(mut self) -> Self {
        self.base.justify = Some(Justify::Start);
        self
    }

    #[must_use]
    pub fn justify_end(mut self) -> Self {
        self.base.justify = Some(Justify::End);
        self
    }

    #[must_use]
    pub fn justify_between(mut self) -> Self {
        self.base.justify = Some(Justify::Between);
        self
    }

    #[must_use]
    pub fn justify_around(mut self) -> Self {
        self.base.justify = Some(Justify::Around);
        self
    }

    #[must_use]
    pub fn flex_grow(mut self) -> Self {
        self.base.flex_grow = Some(true);
        self.base.flex_grow_weight = None;
        self
    }

    /// Set the positive relative rate used to distribute free main-axis space.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] for zero, negative, non-finite, or
    /// unrepresentable weights.
    pub fn flex_grow_weight(mut self, weight: f64) -> Result<Self, StyleValueError> {
        validate_flex_grow_weight(weight)?;
        self.base.flex_grow = None;
        self.base.flex_grow_weight = Some(weight);
        Ok(self)
    }

    #[must_use]
    pub fn flex_shrink(mut self, shrink: bool) -> Self {
        self.base.set_flex_shrink(Some(shrink));
        self
    }

    /// Set the relative rate at which this item gives up its flex basis.
    ///
    /// # Errors
    ///
    /// Returns an error for non-finite or out-of-range weights.
    pub fn flex_shrink_weight(mut self, weight: f64) -> Result<Self, StyleValueError> {
        validate_flex_shrink_weight(weight)?;
        self.base.flex_shrink = None;
        self.base.constraints_mut().flex_shrink_weight = Some(weight);
        Ok(self)
    }

    #[must_use]
    pub fn flex_basis(mut self, basis: Length) -> Self {
        self.base.flex_basis = Some(basis.into());
        self
    }

    #[must_use]
    pub fn flex_wrap(mut self, mode: FlexWrapMode) -> Self {
        self.base.flex_wrap = Some(mode);
        self
    }

    /// Set a bounded explicit grid column count.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] outside 1..=1024.
    pub fn grid_columns(mut self, columns: i64) -> Result<Self, StyleValueError> {
        self.base.grid_columns = Some(grid_value(columns)?);
        self.base.clear_auto_grid_columns();
        if let Some(layout) = &mut self.base.layout_constraints {
            layout.grid_max_content = None;
        }
        self.base.display = Some(DisplayMode::Grid);
        Ok(self)
    }

    /// Use independently content-sized columns, not equal fractional tracks.
    ///
    /// # Errors
    /// Returns [`StyleValueError`] outside 1..=1024.
    pub fn grid_columns_max_content(self, columns: i64) -> Result<Self, StyleValueError> {
        let mut style = self.grid_columns(columns)?;
        style.base.constraints_mut().grid_max_content = Some(true);
        Ok(style)
    }

    /// A responsive equal-track grid over ordinary Box children. Widths are
    /// logical pixels; row heights remain intrinsic. Native width refinement
    /// after mount/resize does not execute Rhai or mutate application state.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError::InvalidAutoGrid`] for invalid width bounds.
    pub fn auto_grid_columns(
        self,
        minimum: f64,
        preferred: f64,
        maximum: f64,
    ) -> Result<Self, StyleValueError> {
        Ok(self.with_auto_grid(crate::AutoGridColumns::new(minimum, preferred, maximum)?))
    }

    /// [`Self::auto_grid_columns`] with bounds that may be rems or theme
    /// tokens, resolved natively in the node's environment
    /// ([`crate::AutoGridColumns::from_lengths`]).
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError::InvalidAutoGrid`] for a relative bound or
    /// invalid pixel bounds.
    pub fn auto_grid_column_lengths(
        self,
        minimum: Length,
        preferred: Length,
        maximum: Length,
    ) -> Result<Self, StyleValueError> {
        Ok(self.with_auto_grid(crate::AutoGridColumns::from_lengths(
            minimum, preferred, maximum,
        )?))
    }

    fn with_auto_grid(mut self, columns: crate::AutoGridColumns) -> Self {
        self.base.constraints_mut().auto_grid_columns = Some(columns);
        self.base.grid_columns = None;
        self.base.constraints_mut().grid_max_content = None;
        self.base.display = Some(DisplayMode::Block);
        self
    }

    /// Set GPUI's width/height ratio, leaving one dimension automatic.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError::InvalidAspectRatio`] for a non-positive,
    /// non-finite or unrepresentable ratio.
    pub fn aspect_ratio(mut self, ratio: f64) -> Result<Self, StyleValueError> {
        self.base.constraints_mut().aspect_ratio = Some(validate_aspect_ratio(ratio)?);
        Ok(self)
    }

    /// Set a bounded explicit grid row count.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] outside 1..=1024.
    pub fn grid_rows(mut self, rows: i64) -> Result<Self, StyleValueError> {
        self.base.clear_auto_grid_columns();
        self.base.clear_intrinsic_grid_rows();
        self.base.grid_rows = Some(grid_value(rows)?);
        self.base.display = Some(DisplayMode::Grid);
        Ok(self)
    }

    /// Set independently content-sized rows, between each row's min-content
    /// floor and max-content ceiling. A later `grid_rows` restores equal
    /// fractional tracks.
    ///
    /// # Errors
    ///
    /// Returns a style value error outside 1..=1024.
    pub fn grid_rows_intrinsic(self, rows: i64) -> Result<Self, StyleValueError> {
        let mut style = self.grid_rows(rows)?;
        style.base.constraints_mut().grid_intrinsic_rows = Some(true);
        Ok(style)
    }

    /// Place an item at a one-based grid cell. Items may deliberately share a
    /// cell; intrinsic track size then includes all of them, even at opacity 0.
    ///
    /// # Errors
    /// Returns [`StyleValueError::InvalidGridCell`] outside 1..=32767.
    pub fn grid_cell(mut self, column: i64, row: i64) -> Result<Self, StyleValueError> {
        let line = |value| {
            u16::try_from(value)
                .ok()
                .filter(|value| *value > 0 && *value <= 32767)
                .ok_or(StyleValueError::InvalidGridCell)
        };
        self.base.constraints_mut().grid_cell = Some((line(column)?, line(row)?));
        Ok(self)
    }

    /// Set a bounded grid column span.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] outside 1..=1024.
    pub fn column_span(mut self, span: i64) -> Result<Self, StyleValueError> {
        self.base.column_span = Some(grid_value(span)?);
        Ok(self)
    }

    /// Set a bounded grid row span.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] outside 1..=1024.
    pub fn row_span(mut self, span: i64) -> Result<Self, StyleValueError> {
        self.base.row_span = Some(grid_value(span)?);
        Ok(self)
    }

    #[must_use]
    pub fn clip(mut self) -> Self {
        self.base.clip = Some(true);
        self
    }

    #[must_use]
    pub fn overflow_x_scroll(mut self) -> Self {
        self.base.overflow_x = Some(OverflowMode::Scroll);
        self
    }

    #[must_use]
    pub fn overflow_y_scroll(mut self) -> Self {
        self.base.overflow_y = Some(OverflowMode::Scroll);
        self
    }

    #[must_use]
    pub fn overflow_scroll(mut self) -> Self {
        self.base.overflow_x = Some(OverflowMode::Scroll);
        self.base.overflow_y = Some(OverflowMode::Scroll);
        self
    }

    #[must_use]
    pub fn overflow_hidden(mut self) -> Self {
        self.base.overflow_x = Some(OverflowMode::Hidden);
        self.base.overflow_y = Some(OverflowMode::Hidden);
        self
    }

    #[must_use]
    pub fn relative(mut self) -> Self {
        self.base.position = Some(PositionMode::Relative);
        self
    }

    #[must_use]
    pub fn absolute(mut self) -> Self {
        self.base.position = Some(PositionMode::Absolute);
        self
    }

    #[must_use]
    pub fn top(mut self, value: Length) -> Self {
        self.base.top = Some(value.into());
        self
    }

    #[must_use]
    pub fn right(mut self, value: Length) -> Self {
        self.base.right = Some(value.into());
        self
    }

    #[must_use]
    pub fn bottom(mut self, value: Length) -> Self {
        self.base.bottom = Some(value.into());
        self
    }

    #[must_use]
    pub fn left(mut self, value: Length) -> Self {
        self.base.left = Some(value.into());
        self
    }

    /// Position at the logical inline start; overrides the matching physical edge.
    #[must_use]
    pub fn inset_start(mut self, value: impl Into<LayoutLength>) -> Self {
        self.base.inset_start = Some(value.into());
        self
    }

    /// Position at the logical inline end; overrides the matching physical edge.
    #[must_use]
    pub fn inset_end(mut self, value: impl Into<LayoutLength>) -> Self {
        self.base.inset_end = Some(value.into());
        self
    }

    /// Set finite unit opacity.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] outside zero through one.
    pub fn opacity(mut self, value: f64) -> Result<Self, StyleValueError> {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(StyleValueError::InvalidOpacity(value));
        }
        self.base.opacity = Some(value);
        Ok(self)
    }

    /// Choose isolated subtree compositing for this style's opacity,
    /// retaining the same layout and native input ownership.
    #[must_use]
    pub fn isolated_opacity(mut self, value: bool) -> Self {
        self.base.isolated_opacity = Some(value);
        self
    }

    /// Fade the composed foreground between two border-box y fractions.
    /// Layout, hits, scrolling and accessibility are unaffected.
    ///
    /// # Errors
    /// Returns `InvalidBottomFade` for invalid or indistinguishable stops.
    pub fn bottom_fade(mut self, start: f64, end: f64) -> Result<Self, StyleValueError> {
        self.base.bottom_fade = Some(BottomFade::linear(start, end)?);
        Ok(self)
    }

    /// Fade the composed foreground in from the first edge and out to the
    /// second edge, using physical X or Y and logical-pixel distances.
    /// A short box proportionally shrinks the ramps. Layout and hit geometry
    /// are unaffected. This replaces any lower-priority alpha fade.
    ///
    /// # Errors
    /// Returns `InvalidEdgeFade` for invalid distances.
    pub fn edge_fade(
        mut self,
        axis: EdgeFadeAxis,
        leading: f64,
        trailing: f64,
    ) -> Result<Self, StyleValueError> {
        self.base.bottom_fade = Some(BottomFade::edges(axis, leading, trailing)?);
        Ok(self)
    }

    /// Conditionally fade scroll viewport edges when more content is hidden.
    /// Requires scrolling on the selected physical axis. Does not change
    /// layout, hit tests, or keyboard navigation.
    ///
    /// # Errors
    /// Returns `InvalidEdgeFade` for invalid distances.
    pub fn scroll_edge_fade(
        mut self,
        axis: EdgeFadeAxis,
        leading: f64,
        trailing: f64,
    ) -> Result<Self, StyleValueError> {
        self.base.bottom_fade = Some(BottomFade::scroll_edges(axis, leading, trailing)?);
        Ok(self)
    }

    /// Overlay a triangular color band on the glyphs of a plain text node.
    ///
    /// # Errors
    /// Returns `InvalidGlyphSweep` for invalid width or phase.
    pub fn glyph_sweep(
        mut self,
        ink: ColorValue,
        half_width: f64,
        phase: f64,
    ) -> Result<Self, StyleValueError> {
        self.base.glyph_sweep = Some(GlyphSweep::overlay(ink, half_width, phase)?);
        Ok(self)
    }

    /// Replace monochrome glyph ink with a traveling premultiplied color band.
    ///
    /// # Errors
    /// Returns an error if width, phase or travel are not valid.
    pub fn glyph_ink_sweep(
        mut self,
        ink: ColorValue,
        half_width: f64,
        travel: f64,
        phase: f64,
    ) -> Result<Self, StyleValueError> {
        self.base.glyph_sweep = Some(GlyphSweep::replace(ink, half_width, travel, phase)?);
        Ok(self)
    }

    /// Explicitly remove any glyph sweep from a less-specific style.
    #[must_use]
    pub fn without_glyph_sweep(mut self) -> Self {
        self.base.glyph_sweep = Some(GlyphSweep::Off);
        self
    }

    /// Clear a fade in a lower-priority base or pseudo-state style.
    #[must_use]
    pub fn without_bottom_fade(mut self) -> Self {
        self.base.bottom_fade = Some(BottomFade::Off);
        self
    }

    /// Reveal a rounded portion, starting on the physical left. Progress
    /// one uses ordinary paint; input and layout never use this mask.
    ///
    /// # Errors
    /// Returns `InvalidPaintReveal` for invalid values.
    pub fn paint_reveal_x(mut self, radius: f64, progress: f64) -> Result<Self, StyleValueError> {
        self.base.paint_reveal_x = Some(PaintRevealX::from_left(radius, progress)?);
        Ok(self)
    }

    /// Remove an authored reveal while preserving other paint attributes.
    #[must_use]
    pub fn without_paint_reveal_x(mut self) -> Self {
        self.base.paint_reveal_x = Some(PaintRevealX::Off);
        self
    }

    /// Blur this node's composed foreground, including its children, before
    /// placement. Zero removes an inherited filter; hit bounds do not expand.
    ///
    /// # Errors
    ///
    /// Returns `InvalidBlurSigma` outside 0–64 finite logical pixels.
    pub fn foreground_blur(mut self, sigma: f64) -> Result<Self, StyleValueError> {
        self.base.foreground_blur = Some(validate_blur_sigma(sigma)?);
        Ok(self)
    }

    /// Desaturate the composed foreground while preserving its alpha. Zero
    /// clears a lower-priority filter. Layout and input geometry are unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error unless the amount is finite and within 0..=1.
    pub fn foreground_grayscale(mut self, amount: f64) -> Result<Self, StyleValueError> {
        self.base.foreground_grayscale = Some(validate_foreground_grayscale(amount)?);
        Ok(self)
    }

    /// Blur the current composition surface behind this element, then draw
    /// its ordinary fill and contents. Zero clears a lower-priority value.
    ///
    /// # Errors
    ///
    /// Returns `InvalidBlurSigma` outside 0–64 finite logical pixels.
    pub fn backdrop_blur(mut self, sigma: f64) -> Result<Self, StyleValueError> {
        self.base.backdrop_blur = Some(validate_blur_sigma(sigma)?);
        Ok(self)
    }

    /// Set a visual-only affine transform for this element's subtree.
    /// Identity explicitly clears a transform in a lower-priority style.
    ///
    /// # Errors
    ///
    /// Returns `InvalidElementTransform` for out-of-range fields.
    pub fn transform(
        mut self,
        transform: crate::ElementTransform,
    ) -> Result<Self, StyleValueError> {
        self.base.transform = Some(transform.validated()?);
        Ok(self)
    }

    #[must_use]
    pub fn visible(mut self, visible: bool) -> Self {
        self.base.visible = Some(visible);
        self
    }

    #[must_use]
    pub fn cursor(mut self, cursor: CursorKind) -> Self {
        self.base.cursor = Some(cursor);
        self
    }

    #[must_use]
    pub fn hit_test(mut self, behavior: HitTestBehavior) -> Self {
        self.base.hit_test = Some(behavior);
        self
    }

    /// Apply one symbolic typography role from the active theme.
    ///
    /// Explicit font properties on the same composed style override the role.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError::InvalidTypographyRole`] for a malformed
    /// name. Whether the role exists is decided by the active theme at render
    /// time.
    pub fn typography(mut self, role: impl Into<String>) -> Result<Self, StyleValueError> {
        let role = role.into();
        if !crate::token::valid_token_segment(&role) {
            return Err(StyleValueError::InvalidTypographyRole(role));
        }
        self.base.typography = Some(role);
        Ok(self)
    }

    /// Set one validated platform font family name.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] for an empty or oversized name.
    pub fn font_family(mut self, family: impl Into<String>) -> Result<Self, StyleValueError> {
        let family = family.into();
        if family.trim().is_empty() || family.len() > 256 {
            return Err(StyleValueError::InvalidFontFamily);
        }
        self.base.font_family = Some(family);
        Ok(self)
    }

    /// Set an ordered font fallback stack.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError::InvalidFontFallbacks`] for empty, duplicate,
    /// oversized, or invalid family names.
    pub fn font_fallbacks(mut self, families: Vec<String>) -> Result<Self, StyleValueError> {
        let unique = families.iter().collect::<BTreeSet<_>>();
        if families.is_empty()
            || families.len() > 16
            || unique.len() != families.len()
            || families
                .iter()
                .any(|family| family.trim().is_empty() || family.len() > 256)
        {
            return Err(StyleValueError::InvalidFontFallbacks);
        }
        self.base.font_fallbacks = Some(families);
        Ok(self)
    }

    /// Set one OpenType feature tag value.
    ///
    /// # Errors
    ///
    /// Returns for invalid four-character tags or values outside 0..=65535.
    pub fn font_feature(
        mut self,
        tag: impl Into<String>,
        value: i64,
    ) -> Result<Self, StyleValueError> {
        let tag = tag.into();
        if tag.len() != 4
            || !tag
                .chars()
                .all(|character| character.is_ascii_alphanumeric())
        {
            return Err(StyleValueError::InvalidFontFeatureTag);
        }
        let value = u32::try_from(value)
            .ok()
            .filter(|value| *value <= 65_535)
            .ok_or(StyleValueError::InvalidFontFeatureValue(value))?;
        self.base
            .font_features
            .get_or_insert_with(BTreeMap::new)
            .insert(tag, value);
        Ok(self)
    }

    /// Set a numeric font weight.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] outside 1..=1000.
    pub fn font_weight(mut self, weight: i64) -> Result<Self, StyleValueError> {
        let weight = u16::try_from(weight)
            .ok()
            .filter(|weight| (1..=1_000).contains(weight))
            .ok_or(StyleValueError::InvalidFontWeight(weight))?;
        self.base.font_weight = Some(weight);
        Ok(self)
    }

    #[must_use]
    pub fn font_slant(mut self, slant: FontSlant) -> Self {
        self.base.font_slant = Some(slant);
        self
    }

    #[must_use]
    pub fn line_height(mut self, value: Length) -> Self {
        self.base.line_height = Some(value);
        self
    }

    /// # Errors
    /// Rejects non-finite or unrepresentable spacing.
    pub fn letter_spacing_px(mut self, value: f64) -> Result<Self, StyleValueError> {
        self.base.letter_spacing = Some(LetterSpacing::pixels(value)?);
        Ok(self)
    }

    /// # Errors
    /// Rejects non-finite or unrepresentable spacing.
    pub fn letter_spacing_em(mut self, value: f64) -> Result<Self, StyleValueError> {
        self.base.letter_spacing = Some(LetterSpacing::em(value)?);
        Ok(self)
    }

    #[must_use]
    pub fn text_align(mut self, align: TextAlignMode) -> Self {
        self.base.text_align = Some(align);
        self
    }

    #[must_use]
    pub fn white_space(mut self, white_space: WhiteSpaceMode) -> Self {
        self.base.white_space = Some(white_space);
        self
    }

    #[must_use]
    pub fn text_ellipsis(mut self) -> Self {
        self.base.text_ellipsis = Some(true);
        self
    }

    /// Clamp visible text to a bounded number of lines.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] outside 1..=10000.
    pub fn line_clamp(mut self, lines: i64) -> Result<Self, StyleValueError> {
        let lines = usize::try_from(lines)
            .ok()
            .filter(|lines| (1..=10_000).contains(lines))
            .ok_or(StyleValueError::InvalidLineClamp(lines))?;
        self.base.line_clamp = Some(lines);
        Ok(self)
    }

    #[must_use]
    pub fn shadow(mut self, shadow: ShadowSpec) -> Self {
        self.base.shadows = Some(vec![shadow]);
        self
    }

    /// Draw a ring while this node owns visible focus, following
    /// the view's focus-indicator policy. In a `group_focus`/`focus_within`
    /// refinement, a visual part instead follows that explicit focus scope.
    /// Zero width clears an inherited ring.
    /// Positive offsets leave a genuinely transparent gap; signed negative
    /// offsets inset the same stroke without changing layout.
    ///
    /// # Errors
    /// Returns [`StyleValueError::InvalidFocusRing`] for invalid/relative lengths.
    pub fn focus_ring(
        mut self,
        width: Length,
        offset: impl Into<LayoutLength>,
        color: ColorValue,
    ) -> Result<Self, StyleValueError> {
        self.base.focus_ring = Some(Box::new(FocusRingSpec::new(width, offset, color)?));
        Ok(self)
    }

    /// Replace the ordered shadow stack. The first layer is visually on top,
    /// matching CSS; an empty stack explicitly clears inherited shadows.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError::TooManyShadows`] for more than 32 layers.
    pub fn shadows(mut self, shadows: Vec<ShadowSpec>) -> Result<Self, StyleValueError> {
        if shadows.len() > 32 {
            return Err(StyleValueError::TooManyShadows);
        }
        self.base.shadows = Some(shadows);
        Ok(self)
    }

    #[must_use]
    pub fn linear_gradient(mut self, gradient: LinearGradientSpec) -> Self {
        self.base.background = Some(Box::new(BackgroundFill::LegacyLinear(gradient)));
        self
    }

    /// Replace the entire background with a stack, topmost layer first.
    #[must_use]
    pub fn layered_gradient(mut self, gradient: LayeredGradient) -> Self {
        self.base.background = Some(Box::new(BackgroundFill::Layers(gradient)));
        self
    }

    /// Apply a finite paint translation along x.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] for non-finite or unrepresentable values.
    pub fn translate_x(mut self, value: f64) -> Result<Self, StyleValueError> {
        validate_translation(value)?;
        self.base.translate_x = Some(value);
        Ok(self)
    }

    /// Apply a finite paint translation along y.
    ///
    /// # Errors
    ///
    /// Returns [`StyleValueError`] for non-finite or unrepresentable values.
    pub fn translate_y(mut self, value: f64) -> Result<Self, StyleValueError> {
        validate_translation(value)?;
        self.base.translate_y = Some(value);
        Ok(self)
    }

    #[must_use]
    pub fn hover(mut self, style: &Self) -> Self {
        merge_pseudo(&mut self.hover, Some(&style.base));
        self
    }

    /// Remove a recipe's hover refinement without changing its idle paint.
    #[must_use]
    pub fn without_hover(mut self) -> Self {
        self.hover = None;
        self
    }

    #[must_use]
    pub fn without_active(mut self) -> Self {
        self.active = None;
        self
    }

    #[must_use]
    pub fn active(mut self, style: &Self) -> Self {
        merge_pseudo(&mut self.active, Some(&style.base));
        self
    }

    #[must_use]
    pub fn focus(mut self, style: &Self) -> Self {
        merge_pseudo(&mut self.focus, Some(&style.base));
        self
    }

    #[must_use]
    pub fn group_focus(mut self, style: &Self) -> Self {
        merge_pseudo(&mut self.group_focus, Some(&style.base));
        self
    }

    #[must_use]
    pub fn group_hover(mut self, style: &Self) -> Self {
        merge_pseudo(&mut self.group_hover, Some(&style.base));
        self
    }

    #[must_use]
    pub fn focus_within(mut self, style: &Self) -> Self {
        merge_pseudo(&mut self.focus_within, Some(&style.base));
        self
    }

    #[must_use]
    pub fn disabled(mut self, style: &Self) -> Self {
        merge_pseudo(&mut self.disabled, Some(&style.base));
        self
    }
}

fn grid_value(value: i64) -> Result<u16, StyleValueError> {
    u16::try_from(value)
        .ok()
        .filter(|value| (1..=1_024).contains(value))
        .ok_or(StyleValueError::InvalidGridValue(value))
}

fn validate_translation(value: f64) -> Result<(), StyleValueError> {
    if value.is_finite() && value.abs() <= f64::from(f32::MAX) {
        Ok(())
    } else {
        Err(StyleValueError::InvalidTranslation(value))
    }
}

fn validate_flex_grow_weight(value: f64) -> Result<(), StyleValueError> {
    if value.is_finite() && value > 0.0 && value <= f64::from(f32::MAX) {
        Ok(())
    } else {
        Err(StyleValueError::InvalidFlexGrowWeight(value))
    }
}

fn validate_flex_shrink_weight(value: f64) -> Result<(), StyleValueError> {
    if (0.0..=1000.0).contains(&value) {
        Ok(())
    } else {
        Err(StyleValueError::InvalidFlexShrinkWeight(value))
    }
}

fn deserialize_flex_shrink_weight<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    let weight = Option::<f64>::deserialize(deserializer)?;
    if let Some(weight) = weight {
        validate_flex_shrink_weight(weight).map_err(serde::de::Error::custom)?;
    }
    Ok(weight)
}

fn merge_pseudo(base: &mut Option<Box<StyleProperties>>, overlay: Option<&StyleProperties>) {
    if let Some(overlay) = overlay {
        base.get_or_insert_with(Box::default).merge(overlay);
    }
}

#[derive(Clone, Copy)]
enum LayoutSlot {
    Width,
    Height,
    MinWidth,
    MaxWidth,
    MinHeight,
    MaxHeight,
    FlexBasis,
    Margin,
    MarginX,
    MarginY,
    MarginTop,
    MarginRight,
    MarginBottom,
    MarginLeft,
    MarginStart,
    MarginEnd,
    Top,
    Right,
    Bottom,
    Left,
    InsetStart,
    InsetEnd,
}

fn with_layout_value(mut style: Style, slot: LayoutSlot, value: LayoutLength) -> Style {
    match slot {
        LayoutSlot::Width => style.base.width = Some(value),
        LayoutSlot::Height => style.base.height = Some(value),
        LayoutSlot::MinWidth => style.base.min_width = Some(value),
        LayoutSlot::MaxWidth => style.base.max_width = Some(value),
        LayoutSlot::MinHeight => style.base.min_height = Some(value),
        LayoutSlot::MaxHeight => style.base.max_height = Some(value),
        LayoutSlot::FlexBasis => style.base.flex_basis = Some(value),
        LayoutSlot::Margin => style.base.margin = LayoutEdgeLengths::all(value),
        LayoutSlot::MarginX => style
            .base
            .margin
            .merge(&LayoutEdgeLengths::horizontal(value)),
        LayoutSlot::MarginY => style.base.margin.merge(&LayoutEdgeLengths::vertical(value)),
        LayoutSlot::MarginTop => style.base.margin.top = Some(value),
        LayoutSlot::MarginRight => style.base.margin.right = Some(value),
        LayoutSlot::MarginBottom => style.base.margin.bottom = Some(value),
        LayoutSlot::MarginLeft => style.base.margin.left = Some(value),
        LayoutSlot::MarginStart => style.base.margin.start = Some(value),
        LayoutSlot::MarginEnd => style.base.margin.end = Some(value),
        LayoutSlot::Top => style.base.top = Some(value),
        LayoutSlot::Right => style.base.right = Some(value),
        LayoutSlot::Bottom => style.base.bottom = Some(value),
        LayoutSlot::Left => style.base.left = Some(value),
        LayoutSlot::InsetStart => style.base.inset_start = Some(value),
        LayoutSlot::InsetEnd => style.base.inset_end = Some(value),
    }
    style
}

fn register_layout_overloads(
    builder: &mut TypeBuilder<Style>,
    name: &'static str,
    slot: LayoutSlot,
    signed: bool,
) {
    builder.with_fn(name, move |style: &mut Style, _: AutoLength| {
        with_layout_value(style.clone(), slot, LayoutLength::Auto)
    });
    if signed {
        builder.with_fn(name, move |style: &mut Style, value: SignedLength| {
            with_layout_value(style.clone(), slot, value.into())
        });
    }
}

fn register_property_specific_layout_methods(builder: &mut TypeBuilder<Style>) {
    for (name, slot) in [
        ("width", LayoutSlot::Width),
        ("height", LayoutSlot::Height),
        ("min_width", LayoutSlot::MinWidth),
        ("max_width", LayoutSlot::MaxWidth),
        ("min_height", LayoutSlot::MinHeight),
        ("max_height", LayoutSlot::MaxHeight),
        ("flex_basis", LayoutSlot::FlexBasis),
    ] {
        register_layout_overloads(builder, name, slot, false);
    }
    for (name, slot) in [
        ("margin", LayoutSlot::Margin),
        ("margin_x", LayoutSlot::MarginX),
        ("margin_y", LayoutSlot::MarginY),
        ("margin_top", LayoutSlot::MarginTop),
        ("margin_right", LayoutSlot::MarginRight),
        ("margin_bottom", LayoutSlot::MarginBottom),
        ("margin_left", LayoutSlot::MarginLeft),
        ("margin_start", LayoutSlot::MarginStart),
        ("margin_end", LayoutSlot::MarginEnd),
        ("top", LayoutSlot::Top),
        ("right", LayoutSlot::Right),
        ("bottom", LayoutSlot::Bottom),
        ("left", LayoutSlot::Left),
        ("inset_start", LayoutSlot::InsetStart),
        ("inset_end", LayoutSlot::InsetEnd),
    ] {
        register_layout_overloads(builder, name, slot, true);
    }
}

impl CustomType for Style {
    fn build(mut builder: TypeBuilder<Self>) {
        builder
            .with_name("Style")
            .with_fn("width", |style: &mut Self, value: Length| {
                style.clone().width(value)
            })
            .with_fn("height", |style: &mut Self, value: Length| {
                style.clone().height(value)
            })
            .with_fn("max_width", |style: &mut Self, value: Length| {
                style.clone().max_width(value)
            })
            .with_fn("gap", |style: &mut Self, value: Length| {
                style.clone().gap(value)
            })
            .with_fn("gap_x", |style: &mut Self, value: Length| {
                style.clone().gap_x(value)
            })
            .with_fn("gap_y", |style: &mut Self, value: Length| {
                style.clone().gap_y(value)
            })
            .with_fn("padding", |style: &mut Self, value: Length| {
                style.clone().padding(value)
            })
            .with_fn("padding_x", |style: &mut Self, value: Length| {
                style.clone().padding_x(value)
            })
            .with_fn("padding_y", |style: &mut Self, value: Length| {
                style.clone().padding_y(value)
            })
            .with_fn("padding_top", |style: &mut Self, value: Length| {
                style.clone().padding_top(value)
            })
            .with_fn("padding_start", |style: &mut Self, value: Length| {
                style.clone().padding_start(value)
            })
            .with_fn("padding_end", |style: &mut Self, value: Length| {
                style.clone().padding_end(value)
            })
            .with_fn("margin_start", |style: &mut Self, value: Length| {
                style.clone().margin_start(value)
            })
            .with_fn("margin_end", |style: &mut Self, value: Length| {
                style.clone().margin_end(value)
            })
            .with_fn("background", |style: &mut Self, value: ColorValue| {
                style.clone().background(value)
            })
            .with_fn("text_color", |style: &mut Self, value: ColorValue| {
                style.clone().text_color(value)
            })
            .with_fn("inherit_text_color", |style: &mut Self| {
                style.clone().inherit_text_color()
            });
        register_border_methods(&mut builder);
        builder
            .with_fn("font_size", |style: &mut Self, value: Length| {
                style.clone().font_size(value)
            })
            .with_fn("flex_row", |style: &mut Self| style.clone().flex_row())
            .with_fn("flex_col", |style: &mut Self| style.clone().flex_col())
            .with_fn("items_center", |style: &mut Self| {
                style.clone().items_center()
            })
            .with_fn("items_start", |style: &mut Self| {
                style.clone().items_start()
            })
            .with_fn("items_end", |style: &mut Self| style.clone().items_end())
            .with_fn("items_baseline", |style: &mut Self| {
                style.clone().items_baseline()
            })
            .with_fn("justify_center", |style: &mut Self| {
                style.clone().justify_center()
            })
            .with_fn("justify_start", |style: &mut Self| {
                style.clone().justify_start()
            })
            .with_fn("justify_end", |style: &mut Self| {
                style.clone().justify_end()
            })
            .with_fn("justify_between", |style: &mut Self| {
                style.clone().justify_between()
            })
            .with_fn("clip", |style: &mut Self| style.clone().clip());
        register_self_alignment_methods(&mut builder);
        register_overflow_methods(&mut builder);
        register_position_methods(&mut builder);
        register_extended_layout_methods(&mut builder);
        register_property_specific_layout_methods(&mut builder);
        register_visual_methods(&mut builder);
        register_text_methods(&mut builder);
        register_state_methods(&mut builder);
        builder.with_fn("merge", |style: &mut Self, overlay: Self| {
            style.clone().merged(&overlay)
        });
    }
}

/// Pseudo-state variants: `style().hover(style()...)` and its siblings.
fn register_state_methods(builder: &mut TypeBuilder<Style>) {
    builder
        .with_fn("hover", |style: &mut Style, state: Style| {
            style.clone().hover(&state)
        })
        .with_fn("active", |style: &mut Style, state: Style| {
            style.clone().active(&state)
        })
        .with_fn("focus", |style: &mut Style, state: Style| {
            style.clone().focus(&state)
        })
        .with_fn("group_focus", |style: &mut Style, state: Style| {
            style.clone().group_focus(&state)
        })
        .with_fn("group_hover", |style: &mut Style, state: Style| {
            style.clone().group_hover(&state)
        })
        .with_fn("focus_within", |style: &mut Style, state: Style| {
            style.clone().focus_within(&state)
        })
        .with_fn("disabled", |style: &mut Style, state: Style| {
            style.clone().disabled(&state)
        });
}

fn register_border_methods(builder: &mut TypeBuilder<Style>) {
    builder
        .with_fn("radius", |style: &mut Style, value: Length| {
            style.clone().radius(value)
        })
        .with_fn("radius_start", |style: &mut Style, value: Length| {
            style.clone().radius_start(value)
        })
        .with_fn("radius_end", |style: &mut Style, value: Length| {
            style.clone().radius_end(value)
        })
        .with_fn("radius_top_left", |style: &mut Style, value: Length| {
            style.clone().radius_top_left(value)
        })
        .with_fn("radius_top_right", |style: &mut Style, value: Length| {
            style.clone().radius_top_right(value)
        })
        .with_fn("radius_bottom_right", |style: &mut Style, value: Length| {
            style.clone().radius_bottom_right(value)
        })
        .with_fn("radius_bottom_left", |style: &mut Style, value: Length| {
            style.clone().radius_bottom_left(value)
        })
        .with_fn("border", |style: &mut Style, value: Length| {
            style.clone().border(value)
        })
        .with_fn("border_top", |style: &mut Style, value: Length| {
            style.clone().border_top(value)
        })
        .with_fn("border_right", |style: &mut Style, value: Length| {
            style.clone().border_right(value)
        })
        .with_fn("border_bottom", |style: &mut Style, value: Length| {
            style.clone().border_bottom(value)
        })
        .with_fn("border_left", |style: &mut Style, value: Length| {
            style.clone().border_left(value)
        })
        .with_fn("border_start", |style: &mut Style, value: Length| {
            style.clone().border_start(value)
        })
        .with_fn("border_end", |style: &mut Style, value: Length| {
            style.clone().border_end(value)
        })
        .with_fn("border_color", |style: &mut Style, value: ColorValue| {
            style.clone().border_color(value)
        })
        .with_fn("border_solid", |style: &mut Style| {
            style.clone().border_solid()
        })
        .with_fn("border_dashed", |style: &mut Style| {
            style.clone().border_dashed()
        });
}

fn register_self_alignment_methods(builder: &mut TypeBuilder<Style>) {
    builder
        .with_fn("self_start", |style: &mut Style| style.clone().self_start())
        .with_fn("self_center", |style: &mut Style| {
            style.clone().self_center()
        })
        .with_fn("self_end", |style: &mut Style| style.clone().self_end())
        .with_fn("self_stretch", |style: &mut Style| {
            style.clone().self_stretch()
        });
}

fn register_overflow_methods(builder: &mut TypeBuilder<Style>) {
    builder
        .with_fn("overflow_x_scroll", |style: &mut Style| {
            style.clone().overflow_x_scroll()
        })
        .with_fn("overflow_y_scroll", |style: &mut Style| {
            style.clone().overflow_y_scroll()
        })
        .with_fn("overflow_scroll", |style: &mut Style| {
            style.clone().overflow_scroll()
        })
        .with_fn("overflow_hidden", |style: &mut Style| {
            style.clone().overflow_hidden()
        });
}

fn register_position_methods(builder: &mut TypeBuilder<Style>) {
    builder
        .with_fn("relative", |style: &mut Style| style.clone().relative())
        .with_fn("absolute", |style: &mut Style| style.clone().absolute())
        .with_fn("top", |style: &mut Style, value: Length| {
            style.clone().top(value)
        })
        .with_fn("right", |style: &mut Style, value: Length| {
            style.clone().right(value)
        })
        .with_fn("bottom", |style: &mut Style, value: Length| {
            style.clone().bottom(value)
        })
        .with_fn("left", |style: &mut Style, value: Length| {
            style.clone().left(value)
        })
        .with_fn("inset_start", |style: &mut Style, value: Length| {
            style.clone().inset_start(value)
        })
        .with_fn("inset_end", |style: &mut Style, value: Length| {
            style.clone().inset_end(value)
        });
}

fn register_extended_layout_methods(builder: &mut TypeBuilder<Style>) {
    register_overflow_row_methods(builder);
    register_flex_methods(builder);
    builder
        .with_fn("min_width", |style: &mut Style, value: Length| {
            style.clone().min_width(value)
        })
        .with_fn("min_height", |style: &mut Style, value: Length| {
            style.clone().min_height(value)
        })
        .with_fn("max_height", |style: &mut Style, value: Length| {
            style.clone().max_height(value)
        })
        .with_fn("padding_right", |style: &mut Style, value: Length| {
            style.clone().padding_right(value)
        })
        .with_fn("padding_bottom", |style: &mut Style, value: Length| {
            style.clone().padding_bottom(value)
        })
        .with_fn("padding_left", |style: &mut Style, value: Length| {
            style.clone().padding_left(value)
        })
        .with_fn("margin", |style: &mut Style, value: Length| {
            style.clone().margin(value)
        })
        .with_fn("margin_x", |style: &mut Style, value: Length| {
            style.clone().margin_x(value)
        })
        .with_fn("margin_y", |style: &mut Style, value: Length| {
            style.clone().margin_y(value)
        })
        .with_fn("margin_top", |style: &mut Style, value: Length| {
            style.clone().margin_top(value)
        })
        .with_fn("margin_right", |style: &mut Style, value: Length| {
            style.clone().margin_right(value)
        })
        .with_fn("margin_bottom", |style: &mut Style, value: Length| {
            style.clone().margin_bottom(value)
        })
        .with_fn("margin_left", |style: &mut Style, value: Length| {
            style.clone().margin_left(value)
        })
        .with_fn("block", |style: &mut Style| style.clone().block())
        .with_fn("grid", |style: &mut Style| style.clone().grid())
        .with_fn("hidden", |style: &mut Style| style.clone().hidden())
        .with_fn("justify_around", |style: &mut Style| {
            style.clone().justify_around()
        })
        .with_fn("flex_wrap", |style: &mut Style| {
            style.clone().flex_wrap(FlexWrapMode::Wrap)
        })
        .with_fn("flex_wrap_reverse", |style: &mut Style| {
            style.clone().flex_wrap(FlexWrapMode::WrapReverse)
        })
        .with_fn("flex_nowrap", |style: &mut Style| {
            style.clone().flex_wrap(FlexWrapMode::NoWrap)
        });
    register_grid_methods(builder);
}

fn register_overflow_row_methods(builder: &mut TypeBuilder<Style>) {
    builder
        .with_fn("overflow_row", |style: &mut Style| {
            style.clone().overflow_row(true)
        })
        .with_fn("overflow_row", |style: &mut Style, enabled: bool| {
            style.clone().overflow_row(enabled)
        })
        .with_fn("overflow_priority", |style: &mut Style, priority: INT| {
            style
                .clone()
                .overflow_priority(priority)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("overflow_required", |style: &mut Style| {
            style.clone().overflow_required()
        });
}

fn register_grid_methods(builder: &mut TypeBuilder<Style>) {
    builder
        .with_fn("grid_cols_max_content", |style: &mut Style, value: INT| {
            style
                .clone()
                .grid_columns_max_content(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("grid_cols", |style: &mut Style, value: INT| {
            style
                .clone()
                .grid_columns(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn(
            "auto_grid_columns",
            |style: &mut Style, minimum: Dynamic, preferred: Dynamic, maximum: Dynamic| {
                style
                    .clone()
                    .auto_grid_column_lengths(
                        grid_bound(minimum)?,
                        grid_bound(preferred)?,
                        grid_bound(maximum)?,
                    )
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn("aspect_ratio", |style: &mut Style, ratio: Dynamic| {
            style
                .clone()
                .aspect_ratio(style_number(ratio)?)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("grid_rows", |style: &mut Style, value: INT| {
            style
                .clone()
                .grid_rows(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("grid_rows_intrinsic", |style: &mut Style, value: INT| {
            style
                .clone()
                .grid_rows_intrinsic(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("col_span", |style: &mut Style, value: INT| {
            style
                .clone()
                .column_span(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("row_span", |style: &mut Style, value: INT| {
            style
                .clone()
                .row_span(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        });
}

fn register_flex_methods(builder: &mut TypeBuilder<Style>) {
    builder
        .with_fn("flex_grow", |style: &mut Style| style.clone().flex_grow())
        .with_fn(
            "flex_grow",
            |style: &mut Style, value: FLOAT| -> Result<Style, Box<EvalAltResult>> {
                style
                    .clone()
                    .flex_grow_weight(value)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn(
            "flex_grow",
            |style: &mut Style, value: INT| -> Result<Style, Box<EvalAltResult>> {
                style
                    .clone()
                    .flex_grow_weight(numeric_to_f64(&value)?)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn("flex_shrink", |style: &mut Style, value: bool| {
            style.clone().flex_shrink(value)
        })
        .with_fn(
            "flex_shrink_weight",
            |style: &mut Style, value: FLOAT| -> Result<Style, Box<EvalAltResult>> {
                style
                    .clone()
                    .flex_shrink_weight(value)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn(
            "flex_shrink_weight",
            |style: &mut Style, value: INT| -> Result<Style, Box<EvalAltResult>> {
                style
                    .clone()
                    .flex_shrink_weight(numeric_to_f64(&value)?)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn("flex_basis", |style: &mut Style, value: Length| {
            style.clone().flex_basis(value)
        });
}

fn parse_edge_fade_axis(axis: &str) -> Result<EdgeFadeAxis, Box<EvalAltResult>> {
    match axis {
        "x" => Ok(EdgeFadeAxis::Horizontal),
        "y" => Ok(EdgeFadeAxis::Vertical),
        _ => Err(Box::new(style_runtime_error(
            "edge fade axis must be x or y".to_owned(),
        ))),
    }
}

fn register_group_masks(builder: &mut TypeBuilder<Style>) {
    builder.with_fn("isolated_opacity", |style: &mut Style, value: bool| {
        style.clone().isolated_opacity(value)
    });
    builder
        .with_fn(
            "paint_reveal_x",
            |style: &mut Style, radius: Dynamic, progress: Dynamic| {
                style
                    .clone()
                    .paint_reveal_x(numeric_to_f64(&radius)?, numeric_to_f64(&progress)?)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn("without_paint_reveal_x", |style: &mut Style| {
            style.clone().without_paint_reveal_x()
        });
    builder
        .with_fn(
            "bottom_fade",
            |style: &mut Style, start: Dynamic, end: Dynamic| {
                style
                    .clone()
                    .bottom_fade(numeric_to_f64(&start)?, numeric_to_f64(&end)?)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn("without_bottom_fade", |style: &mut Style| {
            style.clone().without_bottom_fade()
        })
        .with_fn(
            "edge_fade",
            |style: &mut Style, axis: &str, leading: Dynamic, trailing: Dynamic| {
                style
                    .clone()
                    .edge_fade(
                        parse_edge_fade_axis(axis)?,
                        numeric_to_f64(&leading)?,
                        numeric_to_f64(&trailing)?,
                    )
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn(
            "scroll_edge_fade",
            |style: &mut Style, axis: &str, leading: Dynamic, trailing: Dynamic| {
                style
                    .clone()
                    .scroll_edge_fade(
                        parse_edge_fade_axis(axis)?,
                        numeric_to_f64(&leading)?,
                        numeric_to_f64(&trailing)?,
                    )
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
}

fn register_visual_methods(builder: &mut TypeBuilder<Style>) {
    register_group_masks(builder);
    register_glyph_methods(builder);
    register_surface_methods(builder);
    register_effect_methods(builder);
}

fn register_glyph_methods(builder: &mut TypeBuilder<Style>) {
    builder
        .with_fn(
            "glyph_sweep",
            |style: &mut Style, ink: ColorValue, half_width: Dynamic, phase: Dynamic| {
                style
                    .clone()
                    .glyph_sweep(ink, numeric_to_f64(&half_width)?, numeric_to_f64(&phase)?)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn("without_glyph_sweep", |style: &mut Style| {
            style.clone().without_glyph_sweep()
        })
        .with_fn(
            "glyph_ink_sweep",
            |style: &mut Style,
             ink: ColorValue,
             half_width: Dynamic,
             travel: Dynamic,
             phase: Dynamic| {
                style
                    .clone()
                    .glyph_ink_sweep(
                        ink,
                        numeric_to_f64(&half_width)?,
                        numeric_to_f64(&travel)?,
                        numeric_to_f64(&phase)?,
                    )
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
}

fn register_surface_methods(builder: &mut TypeBuilder<Style>) {
    builder.with_fn("transform", |style: &mut Style, value: Map| {
        style
            .clone()
            .transform(element_transform_from_map(value)?)
            .map_err(|error| Box::new(style_runtime_error(error.to_string())))
    });
    builder
        .with_fn("background", |style: &mut Style, color: PaintColor| {
            style.clone().background(color)
        })
        .with_fn("border_color", |style: &mut Style, color: PaintColor| {
            style.clone().border_color(color)
        })
        .with_fn(
            "layered_gradient",
            |style: &mut Style, stack: LayeredGradient| style.clone().layered_gradient(stack),
        );
    builder
        .with_fn("opacity", |style: &mut Style, value: FLOAT| {
            style
                .clone()
                .opacity(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("foreground_blur", |style: &mut Style, value: FLOAT| {
            style
                .clone()
                .foreground_blur(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("foreground_blur", |style: &mut Style, value: INT| {
            style
                .clone()
                .foreground_blur(numeric_to_f64(&value)?)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("foreground_grayscale", |style: &mut Style, value: FLOAT| {
            style
                .clone()
                .foreground_grayscale(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("foreground_grayscale", |style: &mut Style, value: INT| {
            style
                .clone()
                .foreground_grayscale(numeric_to_f64(&value)?)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("backdrop_blur", |style: &mut Style, value: FLOAT| {
            style
                .clone()
                .backdrop_blur(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("backdrop_blur", |style: &mut Style, value: INT| {
            style
                .clone()
                .backdrop_blur(numeric_to_f64(&value)?)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("opacity", |style: &mut Style, value: INT| {
            style
                .clone()
                .opacity(numeric_to_f64(&value)?)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("visible", |style: &mut Style| style.clone().visible(true))
        .with_fn("invisible", |style: &mut Style| {
            style.clone().visible(false)
        })
        .with_fn("cursor_default", |style: &mut Style| {
            style.clone().cursor(CursorKind::Default)
        })
        .with_fn("cursor_pointer", |style: &mut Style| {
            style.clone().cursor(CursorKind::Pointer)
        })
        .with_fn("cursor_text", |style: &mut Style| {
            style.clone().cursor(CursorKind::Text)
        })
        .with_fn("cursor_move", |style: &mut Style| {
            style.clone().cursor(CursorKind::Move)
        })
        .with_fn("cursor_crosshair", |style: &mut Style| {
            style.clone().cursor(CursorKind::Crosshair)
        })
        .with_fn("cursor_not_allowed", |style: &mut Style| {
            style.clone().cursor(CursorKind::NotAllowed)
        })
        .with_fn("cursor_resize_x", |style: &mut Style| {
            style.clone().cursor(CursorKind::ResizeHorizontal)
        })
        .with_fn("cursor_resize_y", |style: &mut Style| {
            style.clone().cursor(CursorKind::ResizeVertical)
        })
        .with_fn("occlude", |style: &mut Style| {
            style.clone().hit_test(HitTestBehavior::Block)
        })
        .with_fn("occlude_except_scroll", |style: &mut Style| {
            style.clone().hit_test(HitTestBehavior::BlockExceptScroll)
        });
}

fn register_effect_methods(builder: &mut TypeBuilder<Style>) {
    builder
        .with_fn("grid_cell", |style: &mut Style, column: INT, row: INT| {
            style
                .clone()
                .grid_cell(column, row)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn(
            "focus_ring",
            |style: &mut Style, width: Length, offset: Length, color: ColorValue| {
                style
                    .clone()
                    .focus_ring(width, offset, color)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn(
            "focus_ring",
            |style: &mut Style, width: Length, offset: SignedLength, color: ColorValue| {
                style
                    .clone()
                    .focus_ring(width, offset, color)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn("shadow", |style: &mut Style, shadow: ShadowSpec| {
            style.clone().shadow(shadow)
        })
        .with_fn("without_hover", |style: &mut Style| {
            style.clone().without_hover()
        })
        .with_fn("without_active", |style: &mut Style| {
            style.clone().without_active()
        })
        .with_fn("shadows", |style: &mut Style, values: Array| {
            if values.len() > 32 {
                return Err(Box::new(style_runtime_error(
                    StyleValueError::TooManyShadows.to_string(),
                )));
            }
            let shadows = values
                .into_iter()
                .map(|value| {
                    value.try_cast::<ShadowSpec>().ok_or_else(|| {
                        Box::new(style_runtime_error(
                            "shadows expects an array of shadow(...) values".to_owned(),
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            style
                .clone()
                .shadows(shadows)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn(
            "linear_gradient",
            |style: &mut Style, gradient: LinearGradientSpec| {
                style.clone().linear_gradient(gradient)
            },
        )
        .with_fn("translate_x", |style: &mut Style, value: FLOAT| {
            style
                .clone()
                .translate_x(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("translate_x", |style: &mut Style, value: INT| {
            style
                .clone()
                .translate_x(numeric_to_f64(&value)?)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("translate_y", |style: &mut Style, value: FLOAT| {
            style
                .clone()
                .translate_y(value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("translate_y", |style: &mut Style, value: INT| {
            style
                .clone()
                .translate_y(numeric_to_f64(&value)?)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        });
}

fn register_letter_spacing_methods(builder: &mut TypeBuilder<Style>) {
    for (name, method) in [
        (
            "letter_spacing_px",
            Style::letter_spacing_px as fn(Style, f64) -> Result<Style, StyleValueError>,
        ),
        (
            "letter_spacing_em",
            Style::letter_spacing_em as fn(Style, f64) -> Result<Style, StyleValueError>,
        ),
    ] {
        builder.with_fn(name, move |style: &mut Style, value: FLOAT| {
            method(style.clone(), value)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        });
        builder.with_fn(name, move |style: &mut Style, value: INT| {
            method(style.clone(), numeric_to_f64(&value)?)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        });
    }
}

fn register_text_methods(builder: &mut TypeBuilder<Style>) {
    register_letter_spacing_methods(builder);
    builder
        .with_fn("typography", |style: &mut Style, role: ImmutableString| {
            style
                .clone()
                .typography(role.to_string())
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn(
            "font_family",
            |style: &mut Style, family: ImmutableString| {
                style
                    .clone()
                    .font_family(family.to_string())
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn(
            "font_fallbacks",
            |style: &mut Style, families: Array| -> Result<Style, Box<EvalAltResult>> {
                let families = families
                    .into_iter()
                    .map(|family| {
                        family
                            .try_cast::<ImmutableString>()
                            .map(|family| family.to_string())
                    })
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| {
                        Box::new(style_runtime_error(
                            "font_fallbacks values must be strings".to_owned(),
                        ))
                    })?;
                style
                    .clone()
                    .font_fallbacks(families)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn(
            "font_feature",
            |style: &mut Style,
             tag: ImmutableString,
             value: INT|
             -> Result<Style, Box<EvalAltResult>> {
                style
                    .clone()
                    .font_feature(tag.to_string(), value)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        )
        .with_fn("font_weight", |style: &mut Style, weight: INT| {
            style
                .clone()
                .font_weight(weight)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        })
        .with_fn("italic", |style: &mut Style| {
            style.clone().font_slant(FontSlant::Italic)
        })
        .with_fn("not_italic", |style: &mut Style| {
            style.clone().font_slant(FontSlant::Normal)
        })
        .with_fn("line_height", |style: &mut Style, value: Length| {
            style.clone().line_height(value)
        })
        .with_fn("text_start", |style: &mut Style| {
            style.clone().text_align(TextAlignMode::Start)
        })
        .with_fn("text_left", |style: &mut Style| {
            style.clone().text_align(TextAlignMode::Start)
        })
        .with_fn("text_center", |style: &mut Style| {
            style.clone().text_align(TextAlignMode::Center)
        })
        .with_fn("text_end", |style: &mut Style| {
            style.clone().text_align(TextAlignMode::End)
        })
        .with_fn("text_right", |style: &mut Style| {
            style.clone().text_align(TextAlignMode::End)
        })
        .with_fn("whitespace_normal", |style: &mut Style| {
            style.clone().white_space(WhiteSpaceMode::Normal)
        })
        .with_fn("whitespace_nowrap", |style: &mut Style| {
            style.clone().white_space(WhiteSpaceMode::NoWrap)
        })
        .with_fn("text_ellipsis", |style: &mut Style| {
            style.clone().text_ellipsis()
        })
        .with_fn("line_clamp", |style: &mut Style, lines: INT| {
            style
                .clone()
                .line_clamp(lines)
                .map_err(|error| Box::new(style_runtime_error(error.to_string())))
        });
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum PseudoState {
    Hovered,
    Active,
    Focused,
    /// The nearest ancestor-or-self with a `focus` style has focus.
    GroupFocused,
    /// The node or one of its descendants has focus.
    FocusWithin,
    Disabled,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InteractionState {
    states: BTreeSet<PseudoState>,
}

impl InteractionState {
    #[must_use]
    pub fn with(mut self, state: PseudoState) -> Self {
        self.states.insert(state);
        self
    }

    #[must_use]
    pub fn contains(&self, state: PseudoState) -> bool {
        self.states.contains(&state)
    }
}

pub(crate) fn register_style_api(engine: &mut Engine) {
    engine.build_type::<Length>();
    engine.build_type::<AutoLength>();
    engine.build_type::<SignedLength>();
    engine.build_type::<ColorValue>();
    engine.build_type::<PaintColor>();
    engine.build_type::<ShadowSpec>();
    engine.build_type::<LinearGradientSpec>();
    engine.build_type::<LayeredGradient>();
    engine.build_type::<Style>();

    FuncRegistration::new("style")
        .in_global_namespace()
        .register_into_engine(engine, Style::new);
    FuncRegistration::new("layered_gradient")
        .in_global_namespace()
        .register_into_engine(engine, crate::style_fill::layered_gradient);
    FuncRegistration::new("theme_typography")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |role: ImmutableString| -> Result<Style, Box<EvalAltResult>> {
                Style::new()
                    .typography(role.to_string())
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    register_length_constructor(engine, "px", Length::pixels);
    register_length_constructor(engine, "rem", Length::rems);
    register_length_constructor(engine, "relative", Length::relative);
    FuncRegistration::new("auto")
        .in_global_namespace()
        .register_into_engine(engine, || AutoLength);
    register_signed_length_constructor(engine, "offset_px", SignedLength::pixels);
    register_signed_length_constructor(engine, "offset_rem", SignedLength::rems);
    register_signed_length_constructor(engine, "offset_relative", SignedLength::relative);
    FuncRegistration::new("theme_spacing")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |token: ImmutableString| -> Result<Length, Box<EvalAltResult>> {
                Length::theme_spacing(token.as_str())
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    FuncRegistration::new("theme_radius")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |token: ImmutableString| -> Result<Length, Box<EvalAltResult>> {
                Length::theme_radius(token.as_str())
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    register_token_api(engine);
    FuncRegistration::new("rgb")
        .in_global_namespace()
        .register_into_engine(engine, rgb_color);
    FuncRegistration::new("rgba")
        .in_global_namespace()
        .register_into_engine(engine, rgba_color);
    FuncRegistration::new("shadow")
        .in_global_namespace()
        .register_into_engine(engine, shadow_from_map);
    FuncRegistration::new("linear_gradient")
        .in_global_namespace()
        .register_into_engine(engine, linear_gradient_from_map);
    FuncRegistration::new("theme_color")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |token: ImmutableString| -> Result<ColorValue, Box<EvalAltResult>> {
                ColorValue::token(token.as_str())
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    register_color_expression_api(engine);
    FuncRegistration::new("color")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |value: ImmutableString| -> Result<ColorValue, Box<EvalAltResult>> {
                ColorValue::parse(value.as_str())
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
}

/// Named length tokens, length scaling and environment-variant values.
fn register_token_api(engine: &mut Engine) {
    FuncRegistration::new("without_reading_scale")
        .in_global_namespace()
        .register_into_engine(engine, |length: Length| length.without_reading_scale());
    FuncRegistration::new("theme_length")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |path: ImmutableString| -> Result<Length, Box<EvalAltResult>> {
                Length::token(path.as_str())
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    for name in ["*", "times"] {
        FuncRegistration::new(name)
            .in_global_namespace()
            .register_into_engine(
                engine,
                |length: Length, factor: FLOAT| -> Result<Length, Box<EvalAltResult>> {
                    length
                        .scaled(factor)
                        .map_err(|error| Box::new(style_runtime_error(error.to_string())))
                },
            );
        FuncRegistration::new(name)
            .in_global_namespace()
            .register_into_engine(
                engine,
                |length: Length, factor: INT| -> Result<Length, Box<EvalAltResult>> {
                    let factor = i32::try_from(factor).map_err(|_| {
                        Box::new(style_runtime_error(
                            "length scale is out of range".to_owned(),
                        ))
                    })?;
                    length
                        .scaled(FLOAT::from(factor))
                        .map_err(|error| Box::new(style_runtime_error(error.to_string())))
                },
            );
    }
    engine.build_type::<crate::theme_source::EnvTableSource>();
    FuncRegistration::new("by_env")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |keys: Dynamic,
             table: Map|
             -> Result<crate::theme_source::EnvTableSource, Box<EvalAltResult>> {
                crate::theme_source::EnvTableSource::new(keys, table)
                    .map_err(|error| Box::new(style_runtime_error(error)))
            },
        );
}

/// Late-bound color expressions. Each numeric argument takes an integer or a float.
fn register_color_expression_api(engine: &mut Engine) {
    FuncRegistration::new("by_mode")
        .in_global_namespace()
        .register_into_engine(engine, |light: ColorValue, dark: ColorValue| {
            ColorValue::by_mode(light, dark)
        });
    FuncRegistration::new("by_mode")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |table: Map| -> Result<ColorValue, Box<EvalAltResult>> {
                let decode = |key: &str| -> Result<ColorValue, Box<EvalAltResult>> {
                    let value = table.get(key).ok_or_else(|| {
                        Box::new(style_runtime_error(format!(
                            "by_mode expects a map with `{key}` color"
                        )))
                    })?;
                    if let Some(color) = value.read_lock::<ColorValue>() {
                        return Ok(color.clone());
                    }
                    if let Ok(hex) = value.as_int() {
                        let raw = u32::try_from(hex).map_err(|_| {
                            Box::new(style_runtime_error(
                                "by_mode color integers must fit 0xRRGGBBAA".to_owned(),
                            ))
                        })?;
                        return Ok(ColorValue::Literal(Rgba8::from_rgba_hex(raw)));
                    }
                    Err(Box::new(style_runtime_error(format!(
                        "by_mode `{key}` must be a ColorValue or 0xRRGGBBAA integer"
                    ))))
                };
                if table.len() != 2 {
                    return Err(Box::new(style_runtime_error(
                        "by_mode expects only `light` and `dark` entries".to_owned(),
                    )));
                }
                Ok(ColorValue::by_mode(decode("light")?, decode("dark")?))
            },
        );
    FuncRegistration::new("over")
        .in_global_namespace()
        .register_into_engine(engine, |foreground: ColorValue, background: ColorValue| {
            foreground.over(background)
        });
    register_color_mix_overloads(engine, "mix", ColorValue::mix);
    register_color_mix_overloads(engine, "mix_premultiplied", ColorValue::mix_premultiplied);
    FuncRegistration::new("alpha")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |color: ColorValue, alpha: FLOAT| -> Result<ColorValue, Box<EvalAltResult>> {
                color
                    .alpha(alpha)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    FuncRegistration::new("alpha")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |color: ColorValue, alpha: INT| -> Result<ColorValue, Box<EvalAltResult>> {
                color
                    .alpha(numeric_to_f64(&alpha)?)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    FuncRegistration::new("readable")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |color: ColorValue,
             toward: ColorValue,
             background: ColorValue,
             ratio: FLOAT|
             -> Result<ColorValue, Box<EvalAltResult>> {
                color
                    .readable(toward, background, ratio)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    FuncRegistration::new("readable")
        .in_global_namespace()
        .register_into_engine(
            engine,
            |color: ColorValue,
             toward: ColorValue,
             background: ColorValue,
             ratio: INT|
             -> Result<ColorValue, Box<EvalAltResult>> {
                color
                    .readable(toward, background, numeric_to_f64(&ratio)?)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
}

fn register_color_mix_overloads(
    engine: &mut Engine,
    name: &'static str,
    mix: fn(ColorValue, ColorValue, f64) -> Result<ColorValue, StyleValueError>,
) {
    FuncRegistration::new(name)
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |base: ColorValue,
                  other: ColorValue,
                  weight: FLOAT|
                  -> Result<ColorValue, Box<EvalAltResult>> {
                mix(base, other, weight)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    FuncRegistration::new(name)
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |base: ColorValue,
                  other: ColorValue,
                  weight: INT|
                  -> Result<ColorValue, Box<EvalAltResult>> {
                mix(base, other, numeric_to_f64(&weight)?)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
}

fn register_length_constructor(
    engine: &mut Engine,
    name: &str,
    constructor: fn(f64) -> Result<Length, LengthError>,
) {
    FuncRegistration::new(name)
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |value: FLOAT| -> Result<Length, Box<EvalAltResult>> {
                constructor(value).map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    FuncRegistration::new(name)
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |value: INT| -> Result<Length, Box<EvalAltResult>> {
                constructor(numeric_to_f64(&value)?)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
}

fn register_signed_length_constructor(
    engine: &mut Engine,
    name: &str,
    constructor: fn(f64) -> Result<SignedLength, LengthError>,
) {
    FuncRegistration::new(name)
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |value: FLOAT| -> Result<SignedLength, Box<EvalAltResult>> {
                constructor(value).map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
    FuncRegistration::new(name)
        .in_global_namespace()
        .register_into_engine(
            engine,
            move |value: INT| -> Result<SignedLength, Box<EvalAltResult>> {
                constructor(numeric_to_f64(&value)?)
                    .map_err(|error| Box::new(style_runtime_error(error.to_string())))
            },
        );
}

pub(crate) fn numeric_to_f64(value: &impl ToString) -> Result<f64, Box<EvalAltResult>> {
    value.to_string().parse::<f64>().map_err(|_| {
        Box::new(style_runtime_error(
            "numeric length is outside the supported range".to_owned(),
        ))
    })
}

fn rgb_color(value: INT) -> Result<ColorValue, Box<EvalAltResult>> {
    let value = u32::try_from(value)
        .ok()
        .filter(|value| *value <= 0x00ff_ffff)
        .ok_or_else(|| {
            Box::new(style_runtime_error(
                "rgb value must be between 0 and 0xffffff".to_owned(),
            ))
        })?;
    Ok(ColorValue::Literal(Rgba8::from_rgb_hex(value)))
}

fn rgba_color(value: INT) -> Result<ColorValue, Box<EvalAltResult>> {
    let value = u32::try_from(value).map_err(|_| {
        Box::new(style_runtime_error(
            "rgba value must be between 0 and 0xffffffff".to_owned(),
        ))
    })?;
    Ok(ColorValue::Literal(Rgba8::from_rgba_hex(value)))
}

fn shadow_from_map(mut value: Map) -> Result<ShadowSpec, Box<EvalAltResult>> {
    let x = optional_map_number(&mut value, "x")?.unwrap_or(0.0);
    let y = optional_map_number(&mut value, "y")?.unwrap_or(0.0);
    let blur = optional_map_number(&mut value, "blur")?.unwrap_or(0.0);
    let spread = optional_map_number(&mut value, "spread")?.unwrap_or(0.0);
    let inset = match value.remove("inset") {
        None => false,
        Some(value) => value.try_cast::<bool>().ok_or_else(|| {
            Box::new(style_runtime_error(
                "shadow inset must be a bool".to_owned(),
            ))
        })?,
    };
    let color = crate::style_fill::paint_color(
        value
            .remove("color")
            .ok_or_else(|| Box::new(style_runtime_error("shadow requires a color".to_owned())))?,
    )?;
    reject_style_map_unknown(value, "shadow")?;
    ShadowSpec::new(x, y, blur, spread, color)
        .map(|shadow| shadow.with_inset(inset))
        .map_err(|error| Box::new(style_runtime_error(error.to_string())))
}

fn linear_gradient_from_map(mut value: Map) -> Result<LinearGradientSpec, Box<EvalAltResult>> {
    let angle = optional_map_number(&mut value, "angle")?.unwrap_or(180.0);
    let from = value
        .remove("from")
        .and_then(Dynamic::try_cast::<ColorValue>)
        .ok_or_else(|| {
            Box::new(style_runtime_error(
                "linear gradient from must be a ColorValue".to_owned(),
            ))
        })?;
    let to = value
        .remove("to")
        .and_then(Dynamic::try_cast::<ColorValue>)
        .ok_or_else(|| {
            Box::new(style_runtime_error(
                "linear gradient to must be a ColorValue".to_owned(),
            ))
        })?;
    reject_style_map_unknown(value, "linear gradient")?;
    LinearGradientSpec::new(angle, from, to)
        .map_err(|error| Box::new(style_runtime_error(error.to_string())))
}

fn element_transform_from_map(
    mut options: Map,
) -> Result<crate::ElementTransform, Box<EvalAltResult>> {
    let transform = crate::ElementTransform {
        rotate: optional_map_number(&mut options, "rotate")?.unwrap_or(0.),
        scale_x: optional_map_number(&mut options, "scale_x")?.unwrap_or(1.),
        scale_y: optional_map_number(&mut options, "scale_y")?.unwrap_or(1.),
        skew_x: optional_map_number(&mut options, "skew_x")?.unwrap_or(0.),
        skew_y: optional_map_number(&mut options, "skew_y")?.unwrap_or(0.),
        origin_x: optional_map_number(&mut options, "origin_x")?.unwrap_or(0.5),
        origin_y: optional_map_number(&mut options, "origin_y")?.unwrap_or(0.5),
    };
    reject_style_map_unknown(options, "element transform")?;
    Ok(transform)
}

pub(crate) fn optional_map_number(
    value: &mut Map,
    name: &str,
) -> Result<Option<f64>, Box<EvalAltResult>> {
    value
        .remove(name)
        .map(|value| {
            if value.is::<FLOAT>() {
                Ok(value.cast::<FLOAT>())
            } else if value.is::<INT>() {
                numeric_to_f64(&value.cast::<INT>())
            } else {
                Err(Box::new(style_runtime_error(format!(
                    "style field `{name}` must be a number"
                ))))
            }
        })
        .transpose()
}

/// An `auto_grid_columns` bound: a Length, or a number of logical pixels.
fn grid_bound(value: Dynamic) -> Result<Length, Box<EvalAltResult>> {
    if value.is::<Length>() {
        Ok(value.cast::<Length>())
    } else {
        style_number(value).map(Length::Pixels)
    }
}

fn style_number(value: Dynamic) -> Result<f64, Box<EvalAltResult>> {
    if value.is::<FLOAT>() {
        Ok(value.cast::<FLOAT>())
    } else if value.is::<INT>() {
        numeric_to_f64(&value.cast::<INT>())
    } else {
        Err(Box::new(style_runtime_error("expected a number".into())))
    }
}

fn validate_aspect_ratio(ratio: f64) -> Result<f64, StyleValueError> {
    if ratio.is_finite() && (f64::from(f32::MIN_POSITIVE)..=f64::from(f32::MAX)).contains(&ratio) {
        Ok(ratio)
    } else {
        Err(StyleValueError::InvalidAspectRatio(ratio))
    }
}

fn deserialize_aspect_ratio<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    Option::<f64>::deserialize(deserializer)?
        .map(validate_aspect_ratio)
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn validate_blur_sigma(sigma: f64) -> Result<f64, StyleValueError> {
    if (0.0..=64.0).contains(&sigma) {
        Ok(sigma)
    } else {
        Err(StyleValueError::InvalidBlurSigma(sigma))
    }
}

fn deserialize_blur_sigma<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    Option::<f64>::deserialize(deserializer)?
        .map(validate_blur_sigma)
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn validate_foreground_grayscale(amount: f64) -> Result<f64, StyleValueError> {
    if (0.0..=1.0).contains(&amount) {
        Ok(amount)
    } else {
        Err(StyleValueError::InvalidForegroundGrayscale(amount))
    }
}

fn deserialize_foreground_grayscale<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    Option::<f64>::deserialize(deserializer)?
        .map(validate_foreground_grayscale)
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn deserialize_element_transform<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<crate::ElementTransform>, D::Error> {
    Option::<crate::ElementTransform>::deserialize(deserializer)?
        .map(crate::ElementTransform::validated)
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn deserialize_grid_cell<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<(u16, u16)>, D::Error> {
    let value = Option::<(u16, u16)>::deserialize(deserializer)?;
    if value.is_some_and(|(column, row)| column == 0 || column > 32767 || row == 0 || row > 32767) {
        return Err(serde::de::Error::custom(StyleValueError::InvalidGridCell));
    }
    Ok(value)
}

pub(crate) fn reject_style_map_unknown(
    value: Map,
    context: &str,
) -> Result<(), Box<EvalAltResult>> {
    if let Some((name, _)) = value.into_iter().next() {
        Err(Box::new(style_runtime_error(format!(
            "unknown {context} field `{name}`"
        ))))
    } else {
        Ok(())
    }
}

pub(crate) fn style_runtime_error(error: String) -> EvalAltResult {
    EvalAltResult::ErrorRuntime(error.into(), Position::NONE)
}

#[cfg(test)]
mod tests {
    #[test]
    fn bottom_fade_rejects_invalid_stops_and_clears_in_cascade() {
        use super::{BottomFade, Style, StyleProperties};
        let mut engine = rhai::Engine::new();
        super::register_style_api(&mut engine);
        let mask: Style = engine.eval("style().bottom_fade(0, 0.875)").unwrap();
        assert_eq!(
            mask.base.bottom_fade,
            Some(BottomFade::Linear {
                start: 0.,
                end: 0.875
            })
        );
        assert_eq!(
            mask.clone()
                .merged(&Style::new().without_bottom_fade())
                .base
                .bottom_fade,
            Some(BottomFade::Off)
        );
        assert!(
            engine
                .eval::<Style>("style().bottom_fade(0.5,0.500000001)")
                .is_err()
        );
        let malformed = serde_json::json!({"bottom_fade":{"kind":"linear","start":0.9,"end":0.2}});
        assert!(serde_json::from_value::<StyleProperties>(malformed).is_err());
        let encoded = serde_json::to_string(&mask.base).unwrap();
        assert_eq!(
            serde_json::from_str::<StyleProperties>(&encoded).unwrap(),
            mask.base
        );
    }

    #[test]
    fn edge_fade_handles_axis_numeric_bounds_and_the_existing_cascade() {
        use super::{BottomFade, EdgeFadeAxis, Style, StyleProperties};
        let mut engine = rhai::Engine::new();
        super::register_style_api(&mut engine);
        let result: Style = engine
            .eval(r#"style().bottom_fade(0, 1).edge_fade("x", 8, 12.5)"#)
            .unwrap();
        assert_eq!(
            result.base.bottom_fade,
            Some(BottomFade::Edges {
                horizontal: true,
                leading: 8.,
                trailing: 12.5,
            })
        );
        assert_eq!(
            serde_json::from_value::<StyleProperties>(serde_json::to_value(&result.base).unwrap())
                .unwrap(),
            result.base
        );
        let top: Style = engine.eval(r#"style().edge_fade("y", 0, 0)"#).unwrap();
        assert_eq!(result.merged(&top).base.bottom_fade, Some(BottomFade::Off));
        for source in [
            r#"style().edge_fade("vertical", 0, 12)"#,
            r#"style().edge_fade("x", -1, 8)"#,
            r#"style().edge_fade("y", 0, 0.0000001)"#,
            r#"style().edge_fade("y", 4097, 0)"#,
        ] {
            assert!(engine.eval::<Style>(source).is_err(), "{source}");
        }
        assert!(BottomFade::edges(EdgeFadeAxis::Horizontal, f64::NAN, 1.).is_err());
        assert!(
            serde_json::from_value::<StyleProperties>(serde_json::json!({
                "bottom_fade":{"kind":"edges","horizontal":false,"leading":1,"trailing":-1}
            }))
            .is_err()
        );
    }

    #[test]
    fn glyph_sweep_rejects_unbounded_or_invalid_authored_specs() {
        let mut engine = rhai::Engine::new();
        super::register_style_api(&mut engine);
        for source in [
            "style().glyph_sweep(rgb(0xffffff),0,0.4)",
            "style().glyph_sweep(rgb(0xffffff),0.51,0.4)",
            "style().glyph_sweep(rgb(0xffffff),0.2,-1)",
            "style().glyph_sweep(rgb(0xffffff),0.2,1.001)",
        ] {
            assert!(engine.eval::<super::Style>(source).is_err(), "{source}");
        }
        assert!(serde_json::from_value::<super::StyleProperties>(serde_json::json!({
            "glyph_sweep":{"kind":"overlay","ink":{"kind":"token","value":"shine"},"phase":1.5,"half_width":0.2}
        })).is_err());
    }

    #[test]
    fn overflow_layout_and_priorities_preserve_cascade_and_serde() {
        use super::{FlexWrapMode, Style};
        let mut engine = rhai::Engine::new();
        super::register_style_api(&mut engine);
        let optional: Style = engine
            .eval("style().overflow_row().overflow_priority(0)")
            .unwrap();
        assert!(optional.base.overflow_row());
        assert_eq!(optional.base.overflow_priority(), Some(0));
        assert!(
            !optional
                .clone()
                .merged(&Style::new().overflow_row(false))
                .base
                .overflow_row()
        );
        assert_eq!(
            optional
                .clone()
                .merged(&Style::new().overflow_required())
                .base
                .overflow_priority(),
            None
        );
        assert!(!optional.clone().flex_col().base.overflow_row());
        assert!(
            !optional
                .clone()
                .grid_columns(2)
                .unwrap()
                .base
                .overflow_row()
        );
        assert!(
            !optional
                .clone()
                .flex_wrap(FlexWrapMode::Wrap)
                .base
                .overflow_row()
        );
        assert!(
            Style::new()
                .grid_columns(2)
                .unwrap()
                .merged(&optional)
                .base
                .overflow_row()
        );
        assert_eq!(
            serde_json::from_str::<Style>(&serde_json::to_string(&optional).unwrap()).unwrap(),
            optional
        );
        assert!(Style::new().overflow_priority(-1).is_err());
        assert!(Style::new().overflow_priority(65536).is_err());
        assert!(Style::new().base.layout_constraints.is_none());
    }

    #[test]
    fn axis_gaps_keep_cascade_shorthand_and_serde_semantics() {
        use super::{InteractionState, Length, PseudoState, Style};
        let px = Length::Pixels;
        let mut engine = rhai::Engine::new();
        super::register_style_api(&mut engine);
        let split: Style = engine
            .eval("style().gap(px(10)).gap_x(px(3)).gap_y(px(7))")
            .unwrap();
        assert_eq!(split.base.gap_x(), Some(px(3.0)));
        assert_eq!(split.base.gap_y(), Some(px(7.0)));
        let vertical: Style = engine.eval("style().gap_y(px(5))").unwrap();
        let merged = split.clone().merged(&vertical);
        assert_eq!(merged.base.gap_x(), Some(px(3.0)));
        assert_eq!(merged.base.gap_y(), Some(px(5.0)));
        let shorthand = Style::new().gap(px(12.0));
        for through_merge in [false, true] {
            let reset = if through_merge {
                split.clone().merged(&shorthand)
            } else {
                split.clone().gap(px(12.0))
            };
            assert_eq!(reset.base.gap_x(), Some(px(12.0)));
            assert_eq!(reset.base.gap_y(), Some(px(12.0)));
            assert_eq!(reset.base.layout_constraints, None);
        }
        let restored =
            serde_json::from_str::<Style>(&serde_json::to_string(&merged).unwrap()).unwrap();
        assert_eq!(restored, merged);
        let active = split
            .hover(&shorthand)
            .resolve(&InteractionState::default().with(PseudoState::Hovered));
        assert_eq!(active.gap_x(), Some(px(12.0)));
        assert_eq!(active.gap_y(), Some(px(12.0)));
        assert!(Style::new().base.layout_constraints.is_none());
    }

    #[test]
    fn native_text_colors_round_trip_to_the_original_bytes() {
        for red in 0_u32..=255 {
            for alpha in [0, 1, 127, 128, 254, 255] {
                let bytes = (red << 24) | ((255 - red) << 16) | (((red * 73) % 256) << 8) | alpha;
                let native = gpui::rgba(bytes).into();
                assert_eq!(super::Rgba8::from_native_color(native).as_rgba_hex(), bytes);
            }
        }
    }

    #[test]
    fn content_grid_columns_keep_mode_through_merge_and_serde() {
        let content = super::Style::new().grid_columns_max_content(3).unwrap();
        assert!(content.base.grid_columns_max_content());
        assert!(
            serde_json::from_str::<super::Style>(&serde_json::to_string(&content).unwrap())
                .unwrap()
                .base
                .grid_columns_max_content()
        );
        let equal = super::Style::new().grid_columns(2).unwrap();
        assert!(
            !content
                .clone()
                .merged(&equal)
                .base
                .grid_columns_max_content()
        );
        assert!(equal.merged(&content).base.grid_columns_max_content());
        assert!(
            !content
                .clone()
                .auto_grid_columns(40.0, 80.0, 100.0)
                .unwrap()
                .base
                .grid_columns_max_content()
        );
        assert!(super::Style::new().grid_columns_max_content(0).is_err());
        assert!(super::Style::new().grid_columns_max_content(1025).is_err());
    }

    #[test]
    fn intrinsic_rows_keep_their_policy_until_rows_are_explicitly_replaced() {
        let natural = Style::new().grid_rows_intrinsic(3).unwrap();
        let equal = Style::new().grid_rows(2).unwrap();
        let neutral = Style::new().grid_columns(4).unwrap();
        let from_json: Style =
            serde_json::from_str(&serde_json::to_string(&natural).unwrap()).unwrap();
        assert_eq!(from_json.base.grid_rows, Some(3));
        assert!(from_json.base.grid_rows_are_intrinsic());
        assert!(
            natural
                .clone()
                .merged(&neutral)
                .base
                .grid_rows_are_intrinsic()
        );
        let reset = natural.clone().merged(&equal);
        assert_eq!(reset.base.grid_rows, Some(2));
        assert!(!reset.base.grid_rows_are_intrinsic());
        assert!(equal.merged(&natural).base.grid_rows_are_intrinsic());
        let overflow = natural.clone().overflow_row(true);
        assert_eq!(overflow.base.grid_rows, None);
        assert!(!overflow.base.grid_rows_are_intrinsic());
        assert!(!natural.grid_rows(5).unwrap().base.grid_rows_are_intrinsic());
        assert!(Style::new().grid_rows_intrinsic(0).is_err());
        assert!(Style::new().grid_rows_intrinsic(1025).is_err());
    }

    #[test]
    fn text_color_inheritance_resets_survive_merge_state_and_serde() {
        let mut engine = rhai::Engine::new();
        super::register_style_api(&mut engine);
        let colored: super::Style = engine.eval("style().text_color(rgb(0x123456))").unwrap();
        let inherit: super::Style = engine.eval("style().inherit_text_color()").unwrap();
        let reset = colored.clone().merged(&inherit);
        assert_eq!(reset.base.text_color, None);
        assert_eq!(reset.base.inherit_text_color, Some(true));
        assert_eq!(
            reset.clone().merged(&colored).base.text_color,
            colored.base.text_color
        );
        assert_eq!(reset.clone().merged(&colored).base.inherit_text_color, None);
        let hovered = colored
            .clone()
            .hover(&inherit)
            .resolve(&super::InteractionState::default().with(super::PseudoState::Hovered));
        assert_eq!(hovered.text_color, None);
        assert_eq!(hovered.inherit_text_color, Some(true));
        assert_eq!(
            serde_json::from_str::<super::Style>(&serde_json::to_string(&reset).unwrap()).unwrap(),
            reset
        );
    }

    #[test]
    fn grid_cells_validate_merge_and_serialize_without_expanding_default_styles() {
        let mut engine = rhai::Engine::new();
        super::register_style_api(&mut engine);
        let style: super::Style = engine.eval("style().grid_cell(2,3).col_span(2)").unwrap();
        assert_eq!(style.base.grid_cell(), Some((2, 3)));
        assert_eq!(
            serde_json::from_str::<super::Style>(&serde_json::to_string(&style).unwrap()).unwrap(),
            style
        );
        assert_eq!(
            style
                .clone()
                .merged(&engine.eval("style().grid_cell(1,1)").unwrap())
                .base
                .grid_cell(),
            Some((1, 1))
        );
        for source in [
            "style().grid_cell(0,1)",
            "style().grid_cell(1,-1)",
            "style().grid_cell(32768,1)",
        ] {
            assert!(engine.eval::<super::Style>(source).is_err());
        }
        let invalid = serde_json::to_string(&style)
            .unwrap()
            .replace("\"grid_cell\":[2,3]", "\"grid_cell\":[0,3]");
        assert!(serde_json::from_str::<super::Style>(&invalid).is_err());
    }
    #[test]
    fn focus_rings_validate_lengths_clear_and_round_trip() {
        let mut engine = rhai::Engine::new();
        super::register_style_api(&mut engine);
        let style: super::Style = engine
            .eval(r#"style().focus_ring(theme_spacing("xs"),rem(0.125),theme_color("focus_ring"))"#)
            .unwrap();
        let json = serde_json::to_string(&style).unwrap();
        assert_eq!(serde_json::from_str::<super::Style>(&json).unwrap(), style);
        let clear: super::Style = engine
            .eval("style().focus_ring(px(0),px(0),rgba(0))")
            .unwrap();
        assert_eq!(
            style.merged(&clear).base.focus_ring.as_ref().unwrap().width,
            super::Length::Pixels(0.0)
        );
        assert!(
            engine
                .eval::<super::Style>("style().focus_ring(relative(0.5),px(0),rgba(0))")
                .is_err()
        );
        assert!(
            engine
                .eval::<super::Style>("style().focus_ring(px(2),relative(0.5),rgba(0))")
                .is_err()
        );
        let invalid = json.replace(
            "\"unit\":\"rems\",\"value\":0.125",
            "\"unit\":\"relative\",\"value\":0.125",
        );
        assert_ne!(invalid, json);
        assert!(serde_json::from_str::<super::Style>(&invalid).is_err());
        let inset: super::Style = engine
            .eval("style().focus_ring(px(2),offset_px(-2),rgba(0xff))")
            .unwrap();
        assert_eq!(
            inset.base.focus_ring.as_ref().unwrap().offset,
            super::LayoutLength::Signed(super::SignedLength::Pixels(-2.0))
        );
        assert_eq!(
            serde_json::from_str::<super::Style>(&serde_json::to_string(&inset).unwrap()).unwrap(),
            inset
        );
        assert!(
            super::FocusRingSpec::new(
                super::Length::Pixels(2.0),
                super::LayoutLength::Auto,
                super::ColorValue::Literal(super::Rgba8::from_rgb_hex(0))
            )
            .is_err()
        );
    }
    use super::*;

    #[test]
    fn ordered_shadow_stacks_support_inset_signed_spread_and_explicit_clear() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        let style: Style = engine
            .eval(
                r"style().shadows([
            shadow(#{spread:0.5,color:rgba(0x0000000f)}),
            shadow(#{y:1,blur:1,spread:-1,color:rgba(0x00000019)}),
            shadow(#{blur:2,spread:1,color:rgb(0xffffff),inset:true})
        ])",
            )
            .unwrap();
        let layers = style.base.shadows.as_ref().unwrap();
        assert_eq!(layers.len(), 3);
        assert_eq!(layers[0].spread, 0.5);
        assert_eq!(layers[1].spread, -1.0);
        assert!(layers[2].inset);
        assert_eq!(
            serde_json::from_str::<Style>(&serde_json::to_string(&style).unwrap()).unwrap(),
            style
        );
        let clear: Style = engine.eval("style().shadows([])").unwrap();
        assert_eq!(style.merged(&clear).base.shadows, Some(Vec::new()));
        assert!(engine.eval::<Style>("style().shadows([1])").is_err());
        assert!(
            engine
                .eval::<ShadowSpec>("shadow(#{blur:-1,color:rgb(0)})")
                .is_err()
        );
        assert!(
            engine
                .eval::<ShadowSpec>("shadow(#{inset:1,color:rgb(0)})")
                .is_err()
        );
        assert!(
            ShadowSpec::new(
                0.0,
                0.0,
                0.0,
                f64::INFINITY,
                ColorValue::Literal(Rgba8::from_rgb_hex(0))
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<ShadowSpec>(
                r#"{"x":0,"y":0,"blur":-1,"spread":0,"color":{"literal":0}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn removing_recipe_interactions_preserves_base_and_other_states() {
        let base = Style::new()
            .background(ColorValue::Token("surface".into()))
            .hover(&Style::new().background(ColorValue::Token("surface_hover".into())))
            .active(&Style::new().opacity(0.5).unwrap())
            .focus(&Style::new().text_color(ColorValue::Token("focus_ring".into())));
        let quiet = base.clone().without_hover().without_active();
        assert_eq!(quiet.base, base.base);
        assert_eq!(quiet.focus, base.focus);
        assert!(quiet.hover.is_none());
        assert!(quiet.active.is_none());
    }

    #[test]
    fn caller_overlay_wins_deterministically() {
        let base = Style::new()
            .width(Length::pixels(100.0).unwrap())
            .background(ColorValue::Literal(Rgba8::from_rgb_hex(0x0011_1111)));
        let caller = Style::new()
            .width(Length::pixels(240.0).unwrap())
            .text_color(ColorValue::Literal(Rgba8::from_rgb_hex(0x00ff_ffff)));
        let merged = base.merged(&caller);

        assert_eq!(merged.base.width, Some(Length::Pixels(240.0).into()));
        assert_eq!(
            merged
                .base
                .background
                .as_deref()
                .and_then(BackgroundFill::as_solid_value),
            Some(&ColorValue::Literal(Rgba8::from_rgb_hex(0x0011_1111)))
        );
        assert_eq!(
            merged.base.text_color,
            Some(ColorValue::Literal(Rgba8::from_rgb_hex(0x00ff_ffff)))
        );
    }

    #[test]
    fn disabled_pseudo_state_has_final_precedence() {
        let style = Style::new()
            .background(ColorValue::Token("button".to_owned()))
            .hover(&Style::new().background(ColorValue::Token("button_hover".to_owned())))
            .disabled(&Style::new().background(ColorValue::Token("button_disabled".to_owned())));
        let resolved = style.resolve(
            &InteractionState::default()
                .with(PseudoState::Hovered)
                .with(PseudoState::Disabled),
        );
        assert_eq!(
            resolved
                .background
                .as_deref()
                .and_then(BackgroundFill::as_solid_value),
            Some(&ColorValue::Token("button_disabled".to_owned()))
        );
    }

    #[test]
    fn script_builds_typed_styles() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        let style: Style = engine
            .eval(
                r#"
                    style()
                        .flex_col()
                        .self_start()
                        .gap(theme_spacing("sm"))
                        .padding_x(rem(1.5))
                        .radius(theme_radius("md"))
                        .background(rgb(0x112233))
                        .hover(style().background(theme_color("surface_hover")))
                "#,
            )
            .unwrap();
        assert_eq!(style.base.direction, Some(FlexDirection::Column));
        assert_eq!(style.base.align_self, Some(Align::Start));
        assert_eq!(style.base.gap, Some(Length::theme_spacing("sm").unwrap()));
        assert_eq!(
            style.base.radii,
            CornerLengths::all(Length::theme_radius("md").unwrap())
        );
        assert!(style.hover.is_some());
    }

    #[test]
    fn weighted_flex_grow_is_validated_overloaded_and_merges_as_one_property() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        let float: Style = engine.eval("style().flex_grow(2.5)").unwrap();
        let integer: Style = engine.eval("style().flex_grow(3)").unwrap();
        assert_eq!(float.base.flex_grow_weight, Some(2.5));
        assert_eq!(float.base.flex_grow, None);
        assert_eq!(integer.base.flex_grow_weight, Some(3.0));
        for invalid in ["0", "-1"] {
            assert!(
                engine
                    .eval::<Style>(&format!("style().flex_grow({invalid})"))
                    .is_err()
            );
        }
        assert!(Style::new().flex_grow_weight(f64::INFINITY).is_err());

        let standard = Style::new()
            .flex_grow_weight(4.0)
            .unwrap()
            .merged(&Style::new().flex_grow());
        assert_eq!(standard.base.flex_grow, Some(true));
        assert_eq!(standard.base.flex_grow_weight, None);
        let weighted = Style::new()
            .flex_grow()
            .merged(&Style::new().flex_grow_weight(4.0).unwrap());
        assert_eq!(weighted.base.flex_grow, None);
        assert_eq!(weighted.base.flex_grow_weight, Some(4.0));

        let encoded = serde_json::to_string(&weighted).unwrap();
        assert_eq!(serde_json::from_str::<Style>(&encoded).unwrap(), weighted);
    }

    #[test]
    fn merging_an_all_edge_setter_replaces_logical_edges_as_a_chain_does() {
        let base = Style::new()
            .padding_start(Length::Pixels(4.0))
            .radius_start(Length::Pixels(6.0))
            .margin_end(Length::Pixels(2.0))
            .border_start(Length::Pixels(1.0));
        let overlay = Style::new()
            .padding(Length::Pixels(20.0))
            .radius(Length::Pixels(0.0))
            .margin(Length::Pixels(0.0))
            .border(Length::Pixels(3.0));
        let chained = base
            .clone()
            .padding(Length::Pixels(20.0))
            .radius(Length::Pixels(0.0))
            .margin(Length::Pixels(0.0))
            .border(Length::Pixels(3.0));
        assert_eq!(base.clone().merged(&overlay).base, chained.base);
        // One physical edge leaves the logical edge in place, in a chain and in a merge.
        let one_edge = Style::new().padding_left(Length::Pixels(20.0));
        assert_eq!(
            base.clone().merged(&one_edge).base.padding.start,
            Some(Length::Pixels(4.0))
        );
    }

    #[test]
    fn merging_a_background_replaces_a_gradient_and_back() {
        let gradient = LinearGradientSpec::new(
            90.0,
            ColorValue::Literal(Rgba8::from_rgb_hex(0x0011_2233)),
            ColorValue::Literal(Rgba8::from_rgb_hex(0x0044_5566)),
        )
        .unwrap();
        let solid = ColorValue::Literal(Rgba8::from_rgb_hex(0x00aa_bbcc));
        let merged = Style::new()
            .linear_gradient(gradient.clone())
            .merged(&Style::new().background(solid.clone()));
        assert_eq!(
            merged
                .base
                .background
                .as_deref()
                .and_then(BackgroundFill::as_solid_value),
            Some(&solid)
        );
        let merged = Style::new()
            .background(solid)
            .merged(&Style::new().linear_gradient(gradient.clone()));
        assert_eq!(
            merged.base.background.as_deref(),
            Some(&BackgroundFill::LegacyLinear(gradient))
        );
    }

    #[test]
    fn script_builds_extended_layout_paint_and_typography() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        let style: Style = engine
            .eval(
                r#"
                    style()
                        .grid_cols(3).grid_rows(2).col_span(2)
                        .min_width(px(120)).max_height(px(480))
                        .margin_x(px(8)).padding_bottom(px(6))
                        .border_top(px(1)).border_start(px(2))
                        .radius_top_left(px(12)).radius_bottom_right(px(4))
                        .linear_gradient(linear_gradient(#{
                            angle: 135, from: rgb(0x112233), to: rgba(0x445566cc)
                        }))
                        .shadow(shadow(#{ x: 0, y: 8, blur: 24, spread: 2,
                            color: rgba(0x00000066) }))
                        .opacity(0.85).translate_x(-12)
                        .cursor_pointer().occlude_except_scroll().font_family("Avenir Next")
                        .font_fallbacks(["PingFang SC", "Noto Sans"])
                        .font_feature("liga", 0).font_feature("ss01", 1)
                        .font_weight(650).italic().line_height(px(24))
                        .text_center().whitespace_nowrap().text_ellipsis().line_clamp(2)
                "#,
            )
            .unwrap();
        assert_eq!(style.base.display, Some(DisplayMode::Grid));
        assert_eq!(style.base.grid_columns, Some(3));
        assert_eq!(style.base.column_span, Some(2));
        assert_eq!(style.base.opacity, Some(0.85));
        assert_eq!(style.base.translate_x, Some(-12.0));
        assert_eq!(style.base.border_widths.top, Some(Length::Pixels(1.0)));
        assert_eq!(style.base.border_widths.start, Some(Length::Pixels(2.0)));
        assert_eq!(style.base.radii.top_left, Some(Length::Pixels(12.0)));
        assert_eq!(style.base.radii.bottom_right, Some(Length::Pixels(4.0)));
        assert_eq!(style.base.cursor, Some(CursorKind::Pointer));
        assert_eq!(
            style.base.hit_test,
            Some(HitTestBehavior::BlockExceptScroll)
        );
        assert_eq!(style.base.font_family.as_deref(), Some("Avenir Next"));
        assert_eq!(
            style.base.font_fallbacks.as_deref(),
            Some(["PingFang SC".to_owned(), "Noto Sans".to_owned()].as_slice())
        );
        assert_eq!(
            style.base.font_features,
            Some(BTreeMap::from([
                ("liga".to_owned(), 0),
                ("ss01".to_owned(), 1)
            ]))
        );
        assert_eq!(style.base.font_weight, Some(650));
        assert_eq!(style.base.line_clamp, Some(2));
        assert!(matches!(
            style.base.background.as_deref(),
            Some(BackgroundFill::LegacyLinear(_))
        ));
        assert_eq!(style.base.shadows.as_ref().map(Vec::len), Some(1));
        assert!(
            Style::new()
                .font_fallbacks(vec!["Duplicate".to_owned(), "Duplicate".to_owned()])
                .is_err()
        );
        assert!(Style::new().font_feature("bad", 1).is_err());
    }

    #[test]
    fn script_uses_validated_symbolic_typography_roles() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        let style: Style = engine
            .eval(r#"theme_typography("body").font_weight(650)"#)
            .unwrap();
        assert_eq!(style.base.typography.as_deref(), Some("body"));
        assert_eq!(style.base.font_weight, Some(650));
        assert!(
            engine
                .eval::<Style>(r#"style().typography("Body Ish")"#)
                .is_err()
        );
    }

    #[test]
    fn logical_text_alignment_has_start_and_end_names_and_physical_synonyms() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        for (script, align) in [
            ("style().text_start()", TextAlignMode::Start),
            ("style().text_left()", TextAlignMode::Start),
            ("style().text_center()", TextAlignMode::Center),
            ("style().text_end()", TextAlignMode::End),
            ("style().text_right()", TextAlignMode::End),
        ] {
            let style: Style = engine.eval(script).unwrap();
            assert_eq!(style.base.text_align, Some(align), "{script}");
        }
    }

    #[test]
    fn color_expressions_take_integer_factors() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        let accent = || ColorValue::Token("accent".to_owned());
        let surface = || ColorValue::Token("surface".to_owned());
        for (script, expected) in [
            (
                r#"over(theme_color("accent"), theme_color("surface"))"#,
                accent().over(surface()),
            ),
            (
                r#"theme_color("accent").over(theme_color("surface"))"#,
                accent().over(surface()),
            ),
            (
                r#"alpha(theme_color("accent"), 1)"#,
                accent().alpha(1.0).unwrap(),
            ),
            (
                r#"theme_color("accent").alpha(0)"#,
                accent().alpha(0.0).unwrap(),
            ),
            (
                r#"mix(theme_color("accent"), theme_color("surface"), 1)"#,
                accent().mix(surface(), 1.0).unwrap(),
            ),
            (
                r#"readable(theme_color("accent"), theme_color("text_primary"), theme_color("surface"), 4)"#,
                accent()
                    .readable(ColorValue::Token("text_primary".to_owned()), surface(), 4.0)
                    .unwrap(),
            ),
        ] {
            let color: ColorValue = engine
                .eval(script)
                .unwrap_or_else(|error| panic!("{script}: {error}"));
            assert_eq!(color, expected, "{script}");
        }
        for (script, message) in [
            (r#"alpha(theme_color("accent"), 2)"#, "color factor"),
            (
                r#"mix(theme_color("accent"), theme_color("surface"), -1)"#,
                "color factor",
            ),
            (
                r#"readable(theme_color("accent"), theme_color("text_primary"), theme_color("surface"), 22)"#,
                "contrast ratio",
            ),
        ] {
            let error = engine.eval::<ColorValue>(script).unwrap_err().to_string();
            assert!(error.contains(message), "{script}: {error}");
        }
    }

    #[test]
    fn premultiplied_mix_does_not_import_hidden_rgb_or_resolve_tokens_eagerly() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        let red = Rgba8::from_rgba_hex(0xff00_00ff);
        let hidden_blue = Rgba8::from_rgba_hex(0x0000_ff00);
        let source = r#"mix_premultiplied(theme_color("lane"), rgba(0x0000ff00), 0.5)"#;
        let color: ColorValue = engine.eval(source).unwrap();
        assert_eq!(
            color
                .resolve_with(&mut |_| Some(red))
                .unwrap()
                .as_rgba_hex(),
            0xff00_0080
        );
        let green = Rgba8::from_rgba_hex(0x00ff_00ff);
        assert_eq!(
            color
                .resolve_with(&mut |_| Some(green))
                .unwrap()
                .as_rgba_hex(),
            0x00ff_0080
        );
        assert_eq!(red.mix(hidden_blue, 0.5).as_rgba_hex(), 0x8000_8080);
        assert_eq!(
            hidden_blue
                .mix_premultiplied(hidden_blue, 0.5)
                .as_rgba_hex(),
            0
        );
        assert!(
            engine
                .eval::<ColorValue>("mix_premultiplied(rgb(0), rgb(0), 2)")
                .is_err()
        );
        assert_eq!(
            engine
                .eval::<ColorValue>("rgb(0xff0000).mix_premultiplied(rgb(0x00ff00), 1)")
                .unwrap()
                .resolve_with(&mut |_| None),
            Some(green)
        );
    }

    #[test]
    fn source_over_preserves_alpha_and_late_bound_color_leaves() {
        let foreground = Rgba8::from_rgba_hex(0xff00_0080);
        let background = Rgba8::from_rgba_hex(0x0000_ff80);
        assert_eq!(foreground.over(background).as_rgba_hex(), 0xaa00_55c0);
        assert_eq!(
            Rgba8::from_rgba_hex(0x1234_5600).over(background),
            background
        );
        assert_eq!(
            Rgba8::from_rgb_hex(0x0012_3456)
                .over(background)
                .as_rgba_hex(),
            0x1234_56ff
        );
        assert_eq!(
            Rgba8::from_rgba_hex(0)
                .over(Rgba8::from_rgba_hex(0))
                .as_rgba_hex(),
            0
        );
        for alpha in 0..=255 {
            assert_eq!(
                Rgba8::from_rgba_hex(alpha)
                    .over(Rgba8::from_rgb_hex(0x00ff_ffff))
                    .as_rgba_hex(),
                ((255 - alpha) * 0x0101_0100) | 255
            );
        }
        let expression = ColorValue::token("foreground")
            .unwrap()
            .over(ColorValue::token("background").unwrap());
        let resolve = |fg, bg| {
            expression
                .resolve_with(&mut |name| match name {
                    "foreground" => Some(fg),
                    "background" => Some(bg),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(resolve(foreground, background), foreground.over(background));
        assert_ne!(
            resolve(background, foreground),
            resolve(foreground, background)
        );
        assert!(expression.resolve_with(&mut |_| None).is_none());
        let json = serde_json::to_string(&expression).unwrap();
        assert_eq!(
            serde_json::from_str::<ColorValue>(&json).unwrap(),
            expression
        );
    }

    #[test]
    fn theme_color_checks_the_token_path_when_called() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        for path in [
            "accent",
            "surface_hover",
            "text.danger",
            "tabbar.active",
            "table.selection",
            "undefined_token",
        ] {
            let color: ColorValue = engine
                .eval(&format!("theme_color(\"{path}\")"))
                .unwrap_or_else(|error| panic!("{path}: {error}"));
            assert_eq!(color, ColorValue::Token(path.to_owned()));
        }
        for path in [
            "",
            "Accent",
            "text-muted",
            "text.",
            ".danger",
            "a.b.c",
            "text..danger",
            "_accent",
        ] {
            let error = engine
                .eval::<ColorValue>(&format!("theme_color(\"{path}\")"))
                .unwrap_err();
            assert!(
                error.to_string().contains(&format!(
                    "color token `{path}` must be `name` or `namespace.name`"
                )),
                "{path}: {error}"
            );
        }
    }

    #[test]
    fn script_selects_uniform_border_style() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        let dashed: Style = engine.eval("style().border_dashed()").unwrap();
        let solid: Style = engine.eval("style().border_solid()").unwrap();
        assert_eq!(dashed.base.border_style, Some(BorderLineStyle::Dashed));
        assert_eq!(solid.base.border_style, Some(BorderLineStyle::Solid));
    }

    #[test]
    fn script_layout_values_separate_auto_and_signed_offsets_from_lengths() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        let style: Style = engine
            .eval(
                r#"
                    style()
                        .width(auto()).flex_basis(auto())
                        .margin_x(auto()).margin_bottom(offset_relative(-0.5))
                        .top(offset_px(-12)).left(offset_rem(1.5))
                        .inset_start(offset_px(-4)).inset_end(theme_spacing("xs"))
                "#,
            )
            .unwrap();
        assert_eq!(style.base.width, Some(LayoutLength::Auto));
        assert_eq!(
            style.base.inset_start,
            Some(LayoutLength::Signed(SignedLength::Pixels(-4.0)))
        );
        assert_eq!(
            style.base.inset_end,
            Some(LayoutLength::Definite(Length::theme_spacing("xs").unwrap()))
        );
        let auto: Style = engine.eval("style().inset_start(auto())").unwrap();
        assert_eq!(auto.base.inset_start, Some(LayoutLength::Auto));
        let composed = style.clone().merged(&auto);
        assert_eq!(composed.base.inset_start, Some(LayoutLength::Auto));
        assert_eq!(style.base.flex_basis, Some(LayoutLength::Auto));
        assert_eq!(style.base.margin.left, Some(LayoutLength::Auto));
        assert_eq!(style.base.margin.right, Some(LayoutLength::Auto));
        assert_eq!(
            style.base.margin.bottom,
            Some(LayoutLength::Signed(SignedLength::Relative(-0.5)))
        );
        assert_eq!(
            style.base.top,
            Some(LayoutLength::Signed(SignedLength::Pixels(-12.0)))
        );
        assert_eq!(
            style.base.left,
            Some(LayoutLength::Signed(SignedLength::Rems(1.5)))
        );
        assert!(
            engine
                .eval::<Style>("style().padding(offset_px(-1))")
                .is_err()
        );
        assert!(
            engine
                .eval::<Style>("style().width(offset_px(-1))")
                .is_err()
        );
        assert!(serde_json::from_str::<Length>(r#"{"unit":"pixels","value":-1}"#).is_err());
        assert!(serde_json::from_str::<SignedLength>(r#"{"unit":"relative","value":11}"#).is_err());
    }

    #[test]
    fn hairline_token_references_keep_their_resolution_mode_through_script_and_json() {
        let mut engine = Engine::new();
        register_style_api(&mut engine);
        let token: Length = engine
            .eval("theme_length(\"metrics.grid\").without_reading_scale().times(2)")
            .unwrap();
        let ordinary = Length::token("metrics.grid").unwrap().scaled(2.0).unwrap();
        assert_eq!(token, ordinary.without_reading_scale());
        assert_ne!(token, ordinary);
        assert_eq!(
            serde_json::from_str::<Length>(&serde_json::to_string(&token).unwrap()).unwrap(),
            token
        );
        let plain = serde_json::from_str::<Length>(
            r#"{"unit":"token","value":{"path":"metrics.grid","scale":2}}"#,
        )
        .unwrap();
        assert_eq!(plain, ordinary);
        assert!(
            serde_json::from_str::<Length>(
                r#"{"unit":"token","value":{"path":"metrics.grid","reading_scale":"no"}}"#
            )
            .is_err()
        );
        assert_eq!(
            Length::Pixels(1.0).without_reading_scale(),
            Length::Pixels(1.0)
        );
    }

    #[test]
    fn strict_color_literals_share_one_typed_value_path() {
        assert_eq!(
            ColorValue::parse("#abc").unwrap(),
            ColorValue::Literal(Rgba8::from_rgba_hex(0xaabb_ccff))
        );
        assert_eq!(
            ColorValue::parse("rgba(255, 0, 0, 50%)").unwrap(),
            ColorValue::Literal(Rgba8::from_rgba_hex(0xff00_0080))
        );
        assert_eq!(
            ColorValue::parse("hsl(120, 100%, 50%)").unwrap(),
            ColorValue::Literal(Rgba8::from_rgba_hex(0x00ff_00ff))
        );
        assert_eq!(
            ColorValue::parse("hwb(0, 20%, 30%)").unwrap(),
            ColorValue::Literal(Rgba8::from_rgba_hex(0xb333_33ff))
        );
        assert_eq!(
            ColorValue::parse("hwb(120, 40%, 60%, 50%)").unwrap(),
            ColorValue::Literal(Rgba8::from_rgba_hex(0x6666_6680))
        );
        assert_eq!(
            ColorValue::parse("transparent").unwrap(),
            ColorValue::Literal(Rgba8::from_rgba_hex(0))
        );
        assert!(ColorValue::parse("rgb(256, 0, 0)").is_err());
        assert!(ColorValue::parse("not-a-color").is_err());

        let mut engine = Engine::new();
        register_style_api(&mut engine);
        assert_eq!(
            engine
                .eval::<ColorValue>(r##"color("#336699cc")"##)
                .unwrap(),
            ColorValue::Literal(Rgba8::from_rgba_hex(0x3366_99cc))
        );
    }

    #[test]
    fn invalid_lengths_are_rejected() {
        assert_eq!(
            Length::relative(1.5),
            Err(LengthError::InvalidRelative(1.5))
        );
        assert!(Length::pixels(f64::NAN).is_err());
        assert!(Length::theme_spacing("Extra Large").is_err());
        assert!(Length::token("row").is_err());
        assert!(Style::new().opacity(1.1).is_err());
        assert!(Style::new().translate_y(f64::NAN).is_err());
        assert!(Style::new().grid_columns(0).is_err());
        assert!(ShadowSpec::new(0.0, 1.0, -1.0, 0.0, ColorValue::Token("x".into())).is_err());
    }
}
