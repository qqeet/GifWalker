use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Desktop,
    Cursor,
}

// Accept case-insensitive enum names and integer discriminants for compatibility.
macro_rules! setting_enum {
    ($name:ident, $first:ident, $second:ident) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
        pub enum $name {
            #[default]
            $first,
            $second,
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                match Value::deserialize(deserializer)? {
                    Value::String(s) if s.trim().eq_ignore_ascii_case(stringify!($first)) => {
                        Ok(Self::$first)
                    }
                    Value::String(s) if s.trim().eq_ignore_ascii_case(stringify!($second)) => {
                        Ok(Self::$second)
                    }
                    Value::String(s) if s.trim().parse::<i32>().is_ok() => {
                        Ok(if s.trim().parse::<i32>() == Ok(1) {
                            Self::$second
                        } else {
                            Self::$first
                        })
                    }
                    Value::Number(n) if n.is_i64() => Ok(if n.as_i64() == Some(1) {
                        Self::$second
                    } else {
                        Self::$first
                    }),
                    _ => Err(serde::de::Error::custom("invalid settings enum")),
                }
            }
        }
    };
}

setting_enum!(WalkMode, Taskbar, CustomSegment);
setting_enum!(SourceFacing, Right, Left);
setting_enum!(CursorFollowMode, Instant, Smooth);
setting_enum!(CursorFacingMode, Fixed, FlipOnHorizontalMove);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Settings {
    pub desktop_enabled: bool,
    pub cursor_enabled: bool,
    pub gif_path: String,
    pub desktop_managed_asset: String,
    pub original_facing: SourceFacing,
    pub size_px: i32,
    pub speed_px_per_sec: f64,
    pub mode: WalkMode,
    pub vertical_offset_px: i32,
    pub clip_at_taskbar: bool,
    pub custom_left_px: i32,
    pub custom_right_px: i32,
    pub custom_baseline_y_px: i32,
    pub screen_id: String,
    pub click_through: bool,
    pub topmost: bool,
    pub start_with_windows: bool,
    pub cursor_gif_path: String,
    pub cursor_managed_asset: String,
    pub cursor_original_facing: SourceFacing,
    pub cursor_size_px: i32,
    pub cursor_offset_x_px: i32,
    pub cursor_offset_y_px: i32,
    pub cursor_follow_mode: CursorFollowMode,
    pub cursor_lag_ms: i32,
    pub cursor_facing_mode: CursorFacingMode,
    pub cursor_hide_on_fullscreen: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            desktop_enabled: true,
            cursor_enabled: false,
            gif_path: String::new(),
            desktop_managed_asset: String::new(),
            original_facing: SourceFacing::Right,
            size_px: 72,
            speed_px_per_sec: 80.0,
            mode: WalkMode::Taskbar,
            vertical_offset_px: 0,
            clip_at_taskbar: true,
            custom_left_px: 120,
            custom_right_px: 920,
            custom_baseline_y_px: 600,
            screen_id: String::new(),
            click_through: true,
            topmost: true,
            start_with_windows: false,
            cursor_gif_path: String::new(),
            cursor_managed_asset: String::new(),
            cursor_original_facing: SourceFacing::Right,
            cursor_size_px: 64,
            cursor_offset_x_px: 16,
            cursor_offset_y_px: 16,
            cursor_follow_mode: CursorFollowMode::Instant,
            cursor_lag_ms: 80,
            cursor_facing_mode: CursorFacingMode::Fixed,
            cursor_hide_on_fullscreen: true,
            extra: Map::new(),
        }
    }
}

impl Settings {
    pub fn normalize(&mut self) {
        for text in [
            &mut self.gif_path,
            &mut self.desktop_managed_asset,
            &mut self.cursor_gif_path,
            &mut self.cursor_managed_asset,
            &mut self.screen_id,
        ] {
            *text = text.trim().to_owned();
        }
        self.size_px = self.size_px.clamp(24, 320);
        self.speed_px_per_sec = if self.speed_px_per_sec.is_finite() {
            self.speed_px_per_sec.clamp(10.0, 400.0)
        } else {
            80.0
        };
        self.vertical_offset_px = self.vertical_offset_px.clamp(-320, 320);
        if self.custom_left_px > self.custom_right_px {
            std::mem::swap(&mut self.custom_left_px, &mut self.custom_right_px);
        }
        self.cursor_size_px = self.cursor_size_px.clamp(16, 256);
        self.cursor_offset_x_px = self.cursor_offset_x_px.clamp(-320, 320);
        self.cursor_offset_y_px = self.cursor_offset_y_px.clamp(-320, 320);
        self.cursor_lag_ms = self.cursor_lag_ms.clamp(20, 500);
    }

    pub(super) fn parse(bytes: &[u8]) -> Option<Self> {
        let mut body: Map<String, Value> =
            serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).ok()?;
        // Canonicalize only known names, retaining arbitrary future fields verbatim.
        let defaults = serde_json::to_value(Self::default()).ok()?;
        for (key, default) in defaults.as_object()? {
            let aliases: Vec<_> = body
                .keys()
                .filter(|k| k.eq_ignore_ascii_case(key) && *k != key)
                .cloned()
                .collect();
            for alias in aliases {
                let value = body.remove(&alias)?;
                body.entry(key.clone()).or_insert(value);
            }
            if default.is_string()
                && body.get(key) == Some(&Value::Null)
                && default.as_str() == Some("")
            {
                body.remove(key);
            }
        }
        let mut s: Self = serde_json::from_value(Value::Object(body)).ok()?;
        s.normalize();
        Some(s)
    }

    pub fn role_paths(&self, role: Role) -> (&str, &str) {
        self.paths(role)
    }

    pub fn set_role_paths(&mut self, role: Role, original: String, managed: String) {
        self.set_paths(role, original, managed);
    }

    pub(super) fn paths(&self, role: Role) -> (&str, &str) {
        match role {
            Role::Desktop => (&self.gif_path, &self.desktop_managed_asset),
            Role::Cursor => (&self.cursor_gif_path, &self.cursor_managed_asset),
        }
    }

    pub(super) fn set_paths(&mut self, role: Role, original: String, managed: String) {
        match role {
            Role::Desktop => (self.gif_path, self.desktop_managed_asset) = (original, managed),
            Role::Cursor => (self.cursor_gif_path, self.cursor_managed_asset) = (original, managed),
        }
    }
}
