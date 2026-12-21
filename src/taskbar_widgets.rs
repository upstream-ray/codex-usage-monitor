//! Windows Widgets button geometry for left-pinned taskbar placement.
use windows::core::{Result, VARIANT};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, IUIAutomationCondition, TreeScope_Descendants,
    UIA_AutomationIdPropertyId,
};

struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

/// Owned and used only by the background taskbar watcher.
pub struct WidgetsProbe {
    automation: IUIAutomation2,
    by_id: IUIAutomationCondition,
    _com: ComApartment,
}

impl WidgetsProbe {
    pub fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let com = ComApartment;
            let automation =
                CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            // Bound waits for an unresponsive Explorer on the taskbar watcher.
            automation.SetConnectionTimeout(500)?;
            automation.SetTransactionTimeout(500)?;
            let by_id = automation.CreatePropertyCondition(
                UIA_AutomationIdPropertyId,
                &VARIANT::from("WidgetsButton"),
            )?;
            Ok(Self {
                automation,
                by_id,
                _com: com,
            })
        }
    }

    pub fn bounds(&self, taskbar: HWND) -> Result<Option<RECT>> {
        unsafe {
            let root = self.automation.ElementFromHandle(taskbar)?;
            let matches = root.FindAll(TreeScope_Descendants, &self.by_id)?;
            for index in 0..matches.Length()? {
                let button = matches.GetElement(index)?;
                if !button.CurrentIsOffscreen()?.as_bool() {
                    let bounds = button.CurrentBoundingRectangle()?;
                    if bounds.right > bounds.left && bounds.bottom > bounds.top {
                        return Ok(Some(bounds));
                    }
                }
            }
            Ok(None)
        }
    }
}

/// Both rectangles use screen coordinates. Only a button in the leading half
/// of this taskbar should push the left-pinned widget away from its edge.
pub fn left_edge(taskbar: RECT, button: Option<RECT>, gap: i32) -> i32 {
    button
        .filter(|b| {
            let midpoint = taskbar.left + (taskbar.right - taskbar.left) / 2;
            b.left >= taskbar.left
                && b.left < midpoint
                && b.right > b.left
                && b.right <= taskbar.right
                && b.bottom > b.top
                && b.top < taskbar.bottom
                && b.bottom > taskbar.top
        })
        .map_or(taskbar.left, |b| (b.right + gap).min(taskbar.right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_widgets_geometry_leaves_a_gap_and_tracks_the_button_width() {
        let taskbar = RECT {
            left: 0,
            top: 1392,
            right: 3440,
            bottom: 1440,
        };
        let button = RECT {
            left: 6,
            right: 158,
            ..taskbar
        };
        assert_eq!(left_edge(taskbar, Some(button), 8), 166);
        assert_eq!(
            left_edge(
                taskbar,
                Some(RECT {
                    right: 216,
                    ..button
                }),
                8
            ),
            224
        );
        assert_eq!(left_edge(taskbar, None, 8), 0);
        assert_eq!(
            left_edge(
                taskbar,
                Some(RECT {
                    left: 3000,
                    right: 3160,
                    ..button
                }),
                8
            ),
            0
        );
        assert_eq!(
            left_edge(
                taskbar,
                Some(RECT {
                    top: -48,
                    bottom: 0,
                    ..button
                }),
                8
            ),
            0
        );
    }
}
