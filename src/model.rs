use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Size {
    #[serde(rename = "right")]
    pub width: i32,
    #[serde(rename = "bottom")]
    pub height: i32,
}

impl Size {
    pub fn layout(self) -> Result<&'static str> {
        ensure!(
            self.width > 0 && self.height > 0,
            "invalid dimensions: {}x{}",
            self.width,
            self.height
        );
        Ok(if self.width > self.height {
            "Columns"
        } else {
            "Rows"
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Screen {
    pub left: i32,
    pub top: i32,
    #[serde(flatten)]
    pub size: Size,
}

pub fn configure_monitors(config: &mut Value, screens: &[Screen]) -> Result<()> {
    ensure!(!screens.is_empty(), "Windows reported no active screens");
    let mut monitors = Vec::new();
    let mut indices = serde_json::Map::new();
    for (index, screen) in screens.iter().enumerate() {
        // The daemon need not enumerate screens in the same order as Windows.
        indices.insert(index.to_string(), json!(screen));
        monitors.push(json!({
            "workspaces": [{ "name": format!("display-{index}"), "layout": screen.size.layout()? }]
        }));
    }
    config["monitor_index_preferences"] = Value::Object(indices);
    config["monitors"] = Value::Array(monitors);
    Ok(())
}

pub fn cursor_target(left: i32, top: i32, right: i32, bottom: i32) -> Result<(i32, i32)> {
    let width = i64::from(right) - i64::from(left);
    ensure!(
        width > 0 && bottom > top,
        "foreground window has invalid bounds"
    );
    Ok((
        i32::try_from(i64::from(left) + width / 2).context("cursor x overflow")?,
        bottom.checked_sub(10).context("cursor y overflow")?,
    ))
}

#[derive(Deserialize)]
struct Ring<T> {
    elements: Vec<T>,
    focused: usize,
}

impl<T> Ring<T> {
    fn focused(&self) -> Option<&T> {
        self.elements.get(self.focused)
    }
}

#[derive(Deserialize)]
struct State {
    monitors: Ring<Monitor>,
}

#[derive(Deserialize)]
struct Monitor {
    #[serde(rename = "size")]
    screen: Screen,
    workspaces: Ring<Workspace>,
}

#[derive(Deserialize)]
struct Workspace {
    layout: Value,
    layer: String,
    containers: Ring<Container>,
    floating_windows: Ring<Window>,
    monocle_container: Option<Container>,
    maximized_window: Option<Window>,
}

#[derive(Deserialize)]
struct Container {
    windows: Ring<Window>,
}

#[derive(Deserialize)]
struct Window {
    hwnd: isize,
}

impl Workspace {
    fn focused_window(&self) -> Option<&Window> {
        if self.layer == "Floating" {
            return self.floating_windows.focused();
        }
        if let Some(window) = &self.maximized_window {
            return Some(window);
        }
        self.monocle_container
            .as_ref()
            .or_else(|| self.containers.focused())?
            .windows
            .focused()
    }
}

pub fn focused_hwnd(json: &[u8]) -> Result<isize> {
    let state: State = serde_json::from_slice(json).context("invalid komorebi state JSON")?;
    let window = state
        .monitors
        .focused()
        .and_then(|m| m.workspaces.focused())
        .and_then(Workspace::focused_window)
        .context("no focused komorebi window")?;
    Ok(window.hwnd)
}

pub fn verify_state(json: &[u8], screens: &[Screen]) -> Result<()> {
    let state: State = serde_json::from_slice(json).context("invalid komorebi state JSON")?;
    let mut actual: Vec<_> = state.monitors.elements.iter().map(|m| m.screen).collect();
    actual.sort();
    ensure!(
        !actual.is_empty() && actual == screens,
        "komorebi screens {actual:?} differ from Windows {screens:?}"
    );
    for (index, monitor) in state.monitors.elements.iter().enumerate() {
        ensure!(
            monitor.workspaces.elements.len() == 1,
            "monitor {index} must have exactly one workspace"
        );
        let actual = &monitor.workspaces.elements[0].layout;
        let wanted = json!({ "Default": monitor.screen.size.layout()? });
        ensure!(
            actual == &wanted,
            "monitor {index} workspace 0 layout is {actual}, expected {wanted}"
        );
    }
    Ok(())
}

#[derive(Default)]
pub struct Stability {
    consecutive: usize,
}

impl Stability {
    pub fn sample(&mut self, matches: bool, required: usize) -> bool {
        self.consecutive = if matches { self.consecutive + 1 } else { 0 };
        self.consecutive >= required
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(left: i32, width: i32, height: i32) -> Screen {
        Screen {
            left,
            top: 0,
            size: Size { width, height },
        }
    }

    fn state() -> Value {
        json!({"monitors": {"focused": 0, "elements": [{
            "size": screen(0, 1920, 1080),
            "workspaces": {"focused": 0, "elements": [{
                "layout": {"Default": "Columns"},
                "layer": "Tiling",
                "containers": {"focused": 0, "elements": [{
                    "windows": {"focused": 1, "elements": [{"hwnd": 1}, {"hwnd": 2}]}
                }]},
                "floating_windows": {"focused": 0, "elements": [{"hwnd": 3}]}
            }]}
        }]}})
    }

    #[test]
    fn startup_binds_mixed_layouts_to_physical_rectangles() {
        let screens = [
            screen(-900, 900, 1600),
            screen(0, 1920, 1080),
            screen(1920, 900, 1600),
        ];
        let mut config = json!({});
        configure_monitors(&mut config, &screens).unwrap();
        let mut state = state();
        let mut monitors = Vec::new();
        for idx in [1, 2, 0] {
            let mut m = state["monitors"]["elements"][0].clone();
            m["size"] = config["monitor_index_preferences"][idx.to_string()].clone();
            m["workspaces"]["elements"][0]["layout"]["Default"] =
                config["monitors"][idx]["workspaces"][0]["layout"].clone();
            monitors.push(m);
        }
        assert_eq!(
            monitors[0]["workspaces"]["elements"][0]["layout"]["Default"],
            "Columns"
        );
        assert_eq!(
            monitors[1]["workspaces"]["elements"][0]["layout"]["Default"],
            "Rows"
        );
        state["monitors"]["elements"] = Value::Array(monitors);
        verify_state(&serde_json::to_vec(&state).unwrap(), &screens).unwrap();
        state["monitors"]["elements"][1]["size"]["left"] = json!(-900);
        assert!(verify_state(&serde_json::to_vec(&state).unwrap(), &screens).is_err());
        assert!(configure_monitors(&mut config, &[]).is_err());
        assert!(configure_monitors(&mut config, &[screen(0, 0, 100)]).is_err());
    }

    #[test]
    fn state_requires_one_correct_workspace() {
        let screens = [screen(0, 1920, 1080)];
        let mut state = state();
        state["monitors"]["elements"][0]["workspaces"]["elements"][0]["layout"]["Default"] =
            json!("BSP");
        assert!(verify_state(&serde_json::to_vec(&state).unwrap(), &screens).is_err());
        state["monitors"]["elements"][0]["workspaces"]["elements"] = json!([]);
        assert!(verify_state(&serde_json::to_vec(&state).unwrap(), &screens).is_err());
    }

    #[test]
    fn cursor_tracks_the_active_layer_and_stack_not_an_arbitrary_window() {
        let mut state = state();
        let focused = |v: &Value| focused_hwnd(&serde_json::to_vec(v).unwrap());
        assert_eq!(focused(&state).unwrap(), 2);
        let workspace = &mut state["monitors"]["elements"][0]["workspaces"]["elements"][0];
        workspace["layer"] = json!("Floating");
        assert_eq!(focused(&state).unwrap(), 3);
        state["monitors"]["elements"][0]["workspaces"]["elements"][0]["floating_windows"]["elements"] =
            json!([]);
        assert!(focused(&state).is_err());
    }

    #[test]
    fn cursor_uses_integer_width_and_signed_physical_coordinates() {
        assert_eq!(cursor_target(-1921, -100, 0, 1000).unwrap(), (-961, 990));
        assert_eq!(cursor_target(100, 0, 201, 301).unwrap(), (150, 291));
        assert!(cursor_target(1, 0, 1, 100).is_err());
        assert!(cursor_target(0, 2, 100, 1).is_err());
        assert!(cursor_target(0, i32::MIN, 100, i32::MIN + 1).is_err());
    }

    #[test]
    fn stability_resets_on_any_mismatch() {
        let mut stable = Stability::default();
        assert!(!stable.sample(true, 3));
        assert!(!stable.sample(false, 3));
        assert!(!stable.sample(true, 3));
        assert!(!stable.sample(true, 3));
        assert!(stable.sample(true, 3));
    }
}
