use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use gpui::{ClipboardItem, Context, Window};

use crate::{
    app::Scratchpad,
    language::detect_syntax,
    model::{Block, encode_for_editor, layouts},
};

const DOUBLE_TAP_INTERVAL: Duration = Duration::from_millis(450);
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(25);
const CLIPBOARD_POLL_ATTEMPTS: usize = 20;
const MOUSE_RELEASE_SETTLE_DELAY: Duration = Duration::from_millis(35);

#[derive(Clone, Copy, Debug, Default)]
struct CaptureRequest {
    finish_left_drag: bool,
    cursor_x: f64,
    cursor_y: f64,
}

#[derive(Default)]
struct LeftDragState(AtomicU8);

impl LeftDragState {
    fn mouse_down(&self) {
        self.0.store(1, Ordering::Relaxed);
    }

    fn mouse_dragged(&self) {
        self.0.store(2, Ordering::Relaxed);
    }

    fn mouse_up(&self) {
        self.0.store(0, Ordering::Relaxed);
    }

    fn is_dragging(&self) -> bool {
        self.0.load(Ordering::Relaxed) == 2
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CaptureModifier {
    Shift = 1,
    Control = 2,
    Option = 3,
    Command = 4,
}

impl CaptureModifier {
    fn from_binding(binding: &str) -> Option<Self> {
        match binding {
            "double-shift" => Some(Self::Shift),
            "double-control" => Some(Self::Control),
            "double-option" => Some(Self::Option),
            "double-command" => Some(Self::Command),
            _ => None,
        }
    }

    fn from_stored(value: u8) -> Self {
        match value {
            2 => Self::Control,
            3 => Self::Option,
            4 => Self::Command,
            _ => Self::Shift,
        }
    }
}

#[derive(Default)]
struct DoubleTapDetector {
    target: Option<CaptureModifier>,
    target_is_down: bool,
    last_release: Option<Instant>,
    ignore_next_release: bool,
}

impl DoubleTapDetector {
    fn modifier_changed(
        &mut self,
        target: CaptureModifier,
        changed: Option<CaptureModifier>,
        pressed: bool,
        another_modifier_is_down: bool,
        now: Instant,
    ) -> bool {
        if self.target != Some(target) {
            self.reset();
            self.target = Some(target);
        }
        if changed != Some(target) || another_modifier_is_down {
            self.reset_taps();
            return false;
        }

        if pressed {
            if self.target_is_down {
                return false;
            }
            self.target_is_down = true;
            if self
                .last_release
                .is_some_and(|released| now.duration_since(released) <= DOUBLE_TAP_INTERVAL)
            {
                self.last_release = None;
                self.ignore_next_release = true;
                return true;
            }
        } else if self.target_is_down {
            self.target_is_down = false;
            if self.ignore_next_release {
                self.ignore_next_release = false;
                self.last_release = None;
            } else {
                self.last_release = Some(now);
            }
        }
        false
    }

    fn interrupt(&mut self) {
        self.reset_taps();
    }

    fn reset(&mut self) {
        self.target = None;
        self.reset_taps();
    }

    fn reset_taps(&mut self) {
        self.target_is_down = false;
        self.last_release = None;
        self.ignore_next_release = false;
    }
}

#[derive(Clone)]
pub struct GlobalCaptureService {
    enabled: Arc<AtomicBool>,
    modifier: Arc<AtomicU8>,
    listener_started: Arc<AtomicBool>,
    sender: async_channel::Sender<CaptureRequest>,
    requests: async_channel::Receiver<CaptureRequest>,
}

impl GlobalCaptureService {
    pub fn start(enabled: bool, binding: &str) -> Self {
        let service = Self::disabled();
        service.set_binding(binding);
        service.set_enabled(enabled);
        service
    }

    pub fn disabled() -> Self {
        let (sender, receiver) = async_channel::unbounded();
        Self {
            enabled: Arc::new(AtomicBool::new(false)),
            modifier: Arc::new(AtomicU8::new(CaptureModifier::Shift as u8)),
            listener_started: Arc::new(AtomicBool::new(false)),
            sender,
            requests: receiver,
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if enabled
            && self
                .listener_started
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            start_platform_listener(
                self.enabled.clone(),
                self.modifier.clone(),
                self.sender.clone(),
            );
        }
    }

    pub fn set_binding(&self, binding: &str) {
        if let Some(modifier) = CaptureModifier::from_binding(binding) {
            self.modifier.store(modifier as u8, Ordering::Relaxed);
        }
    }

    async fn next_request(&self) -> Option<CaptureRequest> {
        self.requests.recv().await.ok()
    }
}

pub fn is_capture_binding(binding: &str) -> bool {
    CaptureModifier::from_binding(binding).is_some()
}

pub fn capture_binding_for_key(key: &str) -> Option<&'static str> {
    match key {
        "shift" => Some("double-shift"),
        "control" | "ctrl" => Some("double-control"),
        "alt" | "option" => Some("double-option"),
        "cmd" | "command" | "super" => Some("double-command"),
        _ => None,
    }
}

pub fn display_capture_binding(binding: &str) -> Option<&'static str> {
    match binding {
        "double-shift" => Some("⇧ ⇧"),
        "double-control" => Some("⌃ ⌃"),
        "double-option" => Some("⌥ ⌥"),
        "double-command" => Some("⌘ ⌘"),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn start_platform_listener(
    enabled: Arc<AtomicBool>,
    modifier: Arc<AtomicU8>,
    sender: async_channel::Sender<CaptureRequest>,
) {
    use std::thread;

    if let Err(error) = thread::Builder::new()
        .name("scratchpad-global-capture".to_owned())
        .spawn(move || run_macos_listener(enabled, modifier, sender))
    {
        eprintln!("Could not start global capture listener: {error}");
    }
}

#[cfg(not(target_os = "macos"))]
fn start_platform_listener(
    _: Arc<AtomicBool>,
    _: Arc<AtomicU8>,
    _: async_channel::Sender<CaptureRequest>,
) {
}

#[cfg(target_os = "macos")]
fn run_macos_listener(
    enabled: Arc<AtomicBool>,
    modifier: Arc<AtomicU8>,
    sender: async_channel::Sender<CaptureRequest>,
) {
    use core_foundation::{base::TCFType as _, runloop::CFRunLoop, string::CFString};
    use core_graphics::event::{
        CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
        CGEventType, EventField, KeyCode,
    };

    let _ = axuielement::is_process_trusted_with_prompt();
    let detector = Arc::new(Mutex::new(DoubleTapDetector::default()));
    let left_drag_state = Arc::new(LeftDragState::default());
    loop {
        let callback_detector = detector.clone();
        let callback_enabled = enabled.clone();
        let callback_modifier = modifier.clone();
        let callback_sender = sender.clone();
        let callback_left_drag_state = left_drag_state.clone();
        let tap = CGEventTap::new(
            CGEventTapLocation::Session,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::ListenOnly,
            vec![
                CGEventType::FlagsChanged,
                CGEventType::KeyDown,
                CGEventType::LeftMouseDown,
                CGEventType::LeftMouseUp,
                CGEventType::LeftMouseDragged,
                CGEventType::RightMouseDown,
                CGEventType::OtherMouseDown,
            ],
            move |_, event_type, event| {
                let Ok(mut detector) = callback_detector.lock() else {
                    return None;
                };
                if !callback_enabled.load(Ordering::Relaxed) {
                    detector.interrupt();
                    return None;
                }
                match event_type {
                    CGEventType::LeftMouseDown => {
                        callback_left_drag_state.mouse_down();
                    }
                    CGEventType::LeftMouseDragged => {
                        callback_left_drag_state.mouse_dragged();
                    }
                    CGEventType::LeftMouseUp => {
                        callback_left_drag_state.mouse_up();
                    }
                    _ => {}
                }
                if !matches!(event_type, CGEventType::FlagsChanged) {
                    detector.interrupt();
                    return None;
                }

                let target =
                    CaptureModifier::from_stored(callback_modifier.load(Ordering::Relaxed));
                let keycode = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
                let changed = match keycode as u16 {
                    KeyCode::SHIFT | KeyCode::RIGHT_SHIFT => Some(CaptureModifier::Shift),
                    KeyCode::CONTROL | KeyCode::RIGHT_CONTROL => Some(CaptureModifier::Control),
                    KeyCode::OPTION | KeyCode::RIGHT_OPTION => Some(CaptureModifier::Option),
                    KeyCode::COMMAND | KeyCode::RIGHT_COMMAND => Some(CaptureModifier::Command),
                    _ => None,
                };
                let flags = event.get_flags();
                let target_flag = modifier_flag(target);
                let known_flags = CGEventFlags::CGEventFlagShift
                    | CGEventFlags::CGEventFlagControl
                    | CGEventFlags::CGEventFlagAlternate
                    | CGEventFlags::CGEventFlagCommand;
                let another_modifier_is_down = flags.intersects(known_flags & !target_flag);
                if detector.modifier_changed(
                    target,
                    changed,
                    flags.contains(target_flag),
                    another_modifier_is_down,
                    Instant::now(),
                ) {
                    let location = event.location();
                    let _ = callback_sender.try_send(CaptureRequest {
                        finish_left_drag: callback_left_drag_state.is_dragging(),
                        cursor_x: location.x,
                        cursor_y: location.y,
                    });
                }
                None
            },
        );

        let Ok(tap) = tap else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        let Ok(loop_source) = tap.mach_port.create_runloop_source(0) else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        let run_loop = CFRunLoop::get_current();
        let default_mode = CFString::new("kCFRunLoopDefaultMode");
        run_loop.add_source(&loop_source, default_mode.as_concrete_TypeRef());
        tap.enable();
        CFRunLoop::run_current();
    }
}

#[cfg(target_os = "macos")]
fn modifier_flag(modifier: CaptureModifier) -> core_graphics::event::CGEventFlags {
    use core_graphics::event::CGEventFlags;

    match modifier {
        CaptureModifier::Shift => CGEventFlags::CGEventFlagShift,
        CaptureModifier::Control => CGEventFlags::CGEventFlagControl,
        CaptureModifier::Option => CGEventFlags::CGEventFlagAlternate,
        CaptureModifier::Command => CGEventFlags::CGEventFlagCommand,
    }
}

#[cfg(target_os = "macos")]
fn post_left_mouse_up(request: CaptureRequest) -> bool {
    use core_graphics::{
        event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton},
        event_source::{CGEventSource, CGEventSourceStateID},
        geometry::CGPoint,
    };

    if !request.finish_left_drag {
        return false;
    }
    let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        return false;
    };
    let Ok(mouse_up) = CGEvent::new_mouse_event(
        source,
        CGEventType::LeftMouseUp,
        CGPoint::new(request.cursor_x, request.cursor_y),
        CGMouseButton::Left,
    ) else {
        return false;
    };
    mouse_up.post(CGEventTapLocation::Session);
    true
}

#[cfg(not(target_os = "macos"))]
fn post_left_mouse_up(_: CaptureRequest) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn selected_text_from_focused_element() -> Option<String> {
    use axuielement::ax_attribute::AX_SELECTED_TEXT_ATTRIBUTE;

    let system = axuielement::system_wide()?;
    let focused = system.focused_ui_element().ok()??;
    focused
        .string_attribute(AX_SELECTED_TEXT_ATTRIBUTE)
        .ok()
        .flatten()
        .filter(|text| !text.trim().is_empty())
}

#[cfg(not(target_os = "macos"))]
fn selected_text_from_focused_element() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
pub fn post_copy_shortcut() -> bool {
    use core_graphics::{
        event::{CGEvent, CGEventFlags, CGEventTapLocation},
        event_source::{CGEventSource, CGEventSourceStateID},
    };

    const C_KEYCODE: u16 = 0x08;
    let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        return false;
    };
    let Ok(key_down) = CGEvent::new_keyboard_event(source.clone(), C_KEYCODE, true) else {
        return false;
    };
    let Ok(key_up) = CGEvent::new_keyboard_event(source, C_KEYCODE, false) else {
        return false;
    };
    key_down.set_flags(CGEventFlags::CGEventFlagCommand);
    key_up.set_flags(CGEventFlags::CGEventFlagCommand);
    key_down.post(CGEventTapLocation::Session);
    key_up.post(CGEventTapLocation::Session);
    true
}

#[cfg(not(target_os = "macos"))]
pub fn post_copy_shortcut() -> bool {
    false
}

impl Scratchpad {
    pub(crate) fn start_global_capture_task(
        &mut self,
        service: GlobalCaptureService,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.global_capture_task = Some(cx.spawn_in(window, async move |this, cx| {
            let mut request_id = 0_u64;
            loop {
                let Some(request) = service.next_request().await else {
                    return;
                };

                let selected_text = cx
                    .background_executor()
                    .spawn(async { selected_text_from_focused_element() })
                    .await;
                if let Some(text) = selected_text {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.append_captured_block(text, window, cx);
                    });
                    continue;
                }

                request_id = request_id.wrapping_add(1);
                let sentinel = format!(
                    "__scratchpad_global_capture_{}_{}__",
                    std::process::id(),
                    request_id
                );
                let marker = ClipboardItem::new_string(sentinel.clone());
                let previous = cx.update(|_, cx| cx.read_from_clipboard()).ok().flatten();
                if cx
                    .update(|_, cx| cx.write_to_clipboard(marker.clone()))
                    .is_err()
                {
                    continue;
                }
                if post_left_mouse_up(request) {
                    cx.background_executor()
                        .timer(MOUSE_RELEASE_SETTLE_DELAY)
                        .await;
                }
                if !post_copy_shortcut() {
                    restore_clipboard(previous, cx);
                    continue;
                }

                let mut captured = None;
                for _ in 0..CLIPBOARD_POLL_ATTEMPTS {
                    cx.background_executor()
                        .timer(CLIPBOARD_POLL_INTERVAL)
                        .await;
                    let current = cx.update(|_, cx| cx.read_from_clipboard()).ok().flatten();
                    if current.as_ref() != Some(&marker) {
                        captured = current;
                        break;
                    }
                }
                restore_clipboard(previous, cx);

                let Some(text) = captured.and_then(|item| item.text()) else {
                    continue;
                };
                if text.trim().is_empty() {
                    continue;
                }
                let _ = this.update_in(cx, |this, window, cx| {
                    this.append_captured_block(text, window, cx);
                });
            }
        }));
    }

    fn append_captured_block(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_block_boundary_move = None;
        self.dirty_block_ids
            .extend(self.blocks.iter().filter_map(|block| block.id));

        let mut block = Block::empty_text();
        block.body = text;
        block.syntax = detect_syntax(&block.body).id.to_owned();
        self.syntax_styles
            .push(Self::build_block_syntax_styles(&block, cx));
        self.blocks.push(block);
        self.whiteboards.push(None);
        self.whiteboard_thumbnails.push(None);

        let document: gpui::SharedString =
            encode_for_editor(&self.blocks, self.whiteboard_rows).into();
        self.block_layouts = layouts(&document);
        self.editor_document = document.clone();
        self.editor.update(cx, |editor, cx| {
            let selection = editor.selected_range();
            let scroll_offset = editor.scroll_offset();
            editor.set_value(document, window, cx);
            let start = selection.start.min(editor.value().len());
            let end = selection.end.min(editor.value().len());
            editor.set_selected_range(start..end, cx);
            editor.set_scroll_offset(scroll_offset, cx);
        });

        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.mark_dirty_and_schedule_save(cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }
}

fn restore_clipboard(previous: Option<ClipboardItem>, cx: &mut gpui::AsyncWindowContext) {
    let previous = previous.unwrap_or(ClipboardItem {
        entries: Vec::new(),
    });
    let _ = cx.update(|_, cx| cx.write_to_clipboard(previous));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detector_should_trigger_on_second_modifier_press() {
        let start = Instant::now();
        let mut detector = DoubleTapDetector::default();

        assert!(!detector.modifier_changed(
            CaptureModifier::Shift,
            Some(CaptureModifier::Shift),
            true,
            false,
            start,
        ));
        assert!(!detector.modifier_changed(
            CaptureModifier::Shift,
            Some(CaptureModifier::Shift),
            false,
            false,
            start + Duration::from_millis(30),
        ));
        assert!(detector.modifier_changed(
            CaptureModifier::Shift,
            Some(CaptureModifier::Shift),
            true,
            false,
            start + Duration::from_millis(200),
        ));
    }

    #[test]
    fn detector_should_not_trigger_after_intervening_input() {
        let start = Instant::now();
        let mut detector = DoubleTapDetector::default();
        detector.modifier_changed(
            CaptureModifier::Shift,
            Some(CaptureModifier::Shift),
            true,
            false,
            start,
        );
        detector.modifier_changed(
            CaptureModifier::Shift,
            Some(CaptureModifier::Shift),
            false,
            false,
            start + Duration::from_millis(30),
        );
        detector.interrupt();

        assert!(!detector.modifier_changed(
            CaptureModifier::Shift,
            Some(CaptureModifier::Shift),
            true,
            false,
            start + Duration::from_millis(100),
        ));
    }

    #[test]
    fn capture_bindings_should_only_accept_supported_double_modifiers() {
        assert!(is_capture_binding("double-command"));
        assert!(!is_capture_binding("secondary-space"));
    }

    #[test]
    fn left_drag_state_should_be_dragging_after_mouse_movement() {
        let state = LeftDragState::default();
        state.mouse_down();
        state.mouse_dragged();

        assert!(state.is_dragging());
    }

    #[test]
    fn left_drag_state_should_stop_dragging_after_mouse_up() {
        let state = LeftDragState::default();
        state.mouse_down();
        state.mouse_dragged();
        state.mouse_up();

        assert!(!state.is_dragging());
    }
}
