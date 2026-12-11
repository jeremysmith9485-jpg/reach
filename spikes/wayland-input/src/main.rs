//! Phase 0 spike: does Hyprland give us everything the "feels native" mouse model needs?
//!
//! What it exercises (watch the terminal output):
//! * **Absolute mode**: surface-local pointer position → normalized remote coordinates, with a
//!   *custom cursor surface* (stand-in for a forwarded Windows cursor shape). Press `C` to cycle
//!   cursor shapes – this is how remote shape changes will look (zero-latency local cursor).
//! * **Relative / game mode**: press `G` (simulates the host reporting "cursor hidden/clipped").
//!   The client locks the pointer, hides the cursor and prints raw *unaccelerated* deltas and the
//!   event rate (should match your mouse polling rate). `G` or `Escape` returns to absolute.
//! * **Fractional scale**: prints logical size, preferred scale and the *physical* pixel size that
//!   would be requested from the host. Resize the tile and watch it update.
//! * **Tearing control**: reports whether `wp_tearing_control_v1` is available.
//! * **Keyboard**: prints raw evdev keycodes + keysyms so we can see which keys (Super, Alt+Tab…)
//!   Hyprland delivers to a focused client.
//!
//! Run on the Hyprland machine: `cargo run -p spike-wayland-input --release`

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("spike-wayland-input only runs on Linux (Wayland)");
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::run()
}

#[cfg(target_os = "linux")]
mod linux {
    use std::time::{Duration, Instant};

    use smithay_client_toolkit::{
        compositor::{CompositorHandler, CompositorState},
        delegate_registry,
        globals::ProvidesBoundGlobal,
        output::{OutputHandler, OutputState},
        registry::{ProvidesRegistryState, RegistryState},
        registry_handlers,
        seat::{
            pointer::{PointerEvent, PointerEventKind, PointerHandler},
            pointer_constraints::{PointerConstraintsHandler, PointerConstraintsState},
            relative_pointer::{RelativeMotionEvent, RelativePointerHandler, RelativePointerState},
            Capability, SeatHandler, SeatState,
        },
        shell::{
            xdg::{
                window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
                XdgShell,
            },
            WaylandSurface,
        },
        shm::{
            slot::{Buffer, SlotPool},
            Shm, ShmHandler,
        },
    };
    use wayland_client::{
        globals::{registry_queue_init, GlobalList},
        protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
        Connection, Dispatch, QueueHandle, WEnum,
    };
    use wayland_protocols::wp::{
        fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1},
        pointer_constraints::zv1::client::{
            zwp_confined_pointer_v1, zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
        },
        relative_pointer::zv1::client::zwp_relative_pointer_v1,
        tearing_control::v1::client::{wp_tearing_control_manager_v1, wp_tearing_control_v1},
        viewporter::client::{wp_viewport, wp_viewporter},
    };

    const CURSOR_SIZE: i32 = 32;

    // evdev key codes (linux/input-event-codes.h)
    const KEY_ESC: u32 = 1;
    const KEY_Q: u32 = 16;
    const KEY_G: u32 = 34;
    const KEY_C: u32 = 46;

    pub fn run() -> anyhow::Result<()> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
        let qh = queue.handle();

        print_globals(&globals);

        let compositor = CompositorState::bind(&globals, &qh)?;
        let shm = Shm::bind(&globals, &qh)?;
        let xdg = XdgShell::bind(&globals, &qh)?;

        let surface = compositor.create_surface(&qh);
        let window = xdg.create_window(surface.clone(), WindowDecorations::ServerDefault, &qh);
        window.set_title("Reach input spike");
        window.set_app_id("dev.reach.spike-input");
        window.set_min_size(Some((200, 150)));

        let fractional_mgr = globals
            .bind::<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ())
            .ok();
        let viewporter = globals.bind::<wp_viewporter::WpViewporter, _, _>(&qh, 1..=1, ()).ok();
        let tearing_mgr = globals
            .bind::<wp_tearing_control_manager_v1::WpTearingControlManagerV1, _, _>(&qh, 1..=1, ())
            .ok();

        let fractional = fractional_mgr.as_ref().map(|m| m.get_fractional_scale(&surface, &qh, ()));
        let viewport = viewporter.as_ref().map(|v| v.get_viewport(&surface, &qh, ()));
        match &tearing_mgr {
            Some(m) => {
                let t = m.get_tearing_control(&surface, &qh, ());
                t.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Async);
                println!("[tearing] wp_tearing_control_v1 available -> async presentation requested");
            }
            None => println!("[tearing] wp_tearing_control_v1 NOT available"),
        }
        println!(
            "[scale] fractional-scale: {}  viewporter: {}",
            fractional.is_some(),
            viewport.is_some()
        );

        window.commit();

        let cursor_surface = compositor.create_surface(&qh);
        let pool = SlotPool::new(1 << 20, &shm)?;

        let mut app = App {
            registry_state: RegistryState::new(&globals),
            seat_state: SeatState::new(&globals, &qh),
            output_state: OutputState::new(&globals, &qh),
            _compositor: compositor,
            shm,
            _xdg: xdg,
            relative_state: RelativePointerState::bind(&globals, &qh),
            constraints_state: PointerConstraintsState::bind(&globals, &qh),
            window,
            viewport,
            _fractional: fractional,
            pool,
            buffer: None,
            cursor_surface,
            cursor_shape: 0,
            logical: (640, 400),
            scale120: 120,
            configured: false,
            pointer: None,
            keyboard: None,
            relative: None,
            lock: None,
            locked_active: false,
            game_mode: false,
            enter_serial: 0,
            last_abs_print: Instant::now(),
            rel: RelStats::default(),
            exit: false,
        };

        println!("\nControls: G = toggle game (pointer-lock) mode, Esc = leave game mode, C = cycle cursor, Q = quit\n");
        while !app.exit {
            queue.blocking_dispatch(&mut app)?;
        }
        Ok(())
    }

    fn print_globals(globals: &GlobalList) {
        let interesting = [
            "zwp_pointer_constraints_v1",
            "zwp_relative_pointer_manager_v1",
            "wp_fractional_scale_manager_v1",
            "wp_viewporter",
            "wp_tearing_control_manager_v1",
            "wp_cursor_shape_manager_v1",
            "wp_presentation",
            "wp_content_type_manager_v1",
            "zwp_linux_dmabuf_v1",
            "wp_linux_drm_syncobj_manager_v1",
            "zwp_keyboard_shortcuts_inhibit_manager_v1",
            "wl_data_device_manager",
            "zwp_primary_selection_device_manager_v1",
        ];
        let list = globals.contents().clone_list();
        println!("[globals] relevant protocols advertised by the compositor:");
        for name in interesting {
            let found = list.iter().find(|g| g.interface == name);
            match found {
                Some(g) => println!("    ✔ {name} v{}", g.version),
                None => println!("    ✘ {name}"),
            }
        }
    }

    #[derive(Default)]
    struct RelStats {
        window_start: Option<Instant>,
        events: u64,
        sum_accel: (f64, f64),
        sum_raw: (f64, f64),
        last_utime: Option<u64>,
        min_dt_us: u64,
        max_dt_us: u64,
    }

    struct App {
        registry_state: RegistryState,
        seat_state: SeatState,
        output_state: OutputState,
        _compositor: CompositorState,
        shm: Shm,
        _xdg: XdgShell,
        relative_state: RelativePointerState,
        constraints_state: PointerConstraintsState,
        window: Window,
        viewport: Option<wp_viewport::WpViewport>,
        _fractional: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
        pool: SlotPool,
        buffer: Option<Buffer>,
        cursor_surface: wl_surface::WlSurface,
        cursor_shape: usize,
        logical: (u32, u32),
        /// Preferred scale × 120 (wp_fractional_scale_v1 units).
        scale120: u32,
        configured: bool,
        pointer: Option<wl_pointer::WlPointer>,
        keyboard: Option<wl_keyboard::WlKeyboard>,
        relative: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
        lock: Option<zwp_locked_pointer_v1::ZwpLockedPointerV1>,
        locked_active: bool,
        game_mode: bool,
        enter_serial: u32,
        last_abs_print: Instant,
        rel: RelStats,
        exit: bool,
    }

    impl App {
        fn physical(&self) -> (u32, u32) {
            // Round to even: the host encoder rejects odd dimensions (see docs/spikes/RESULTS.md).
            let w = (self.logical.0 as u64 * self.scale120 as u64 + 60) / 120;
            let h = (self.logical.1 as u64 * self.scale120 as u64 + 60) / 120;
            ((w as u32) & !1, (h as u32) & !1)
        }

        fn report_size(&self) {
            let (pw, ph) = self.physical();
            println!(
                "[size] logical {}x{} @ scale {:.3} -> request host display {}x{} physical",
                self.logical.0,
                self.logical.1,
                self.scale120 as f64 / 120.0,
                pw,
                ph
            );
        }

        fn draw(&mut self) {
            if !self.configured {
                return;
            }
            let (w, h) = if self.viewport.is_some() { self.physical() } else { self.logical };
            let (w, h) = (w.max(2), h.max(2));
            let stride = w as i32 * 4;
            let (buffer, canvas) = match self.pool.create_buffer(
                w as i32,
                h as i32,
                stride,
                wl_shm::Format::Xrgb8888,
            ) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("buffer alloc failed: {e}");
                    return;
                }
            };
            // Checkerboard stand-in for the remote desktop; tint shows the current mode.
            let tint: u32 = if self.game_mode { 0x00_30_10_10 } else { 0x00_10_20_30 };
            for (i, px) in canvas.chunks_exact_mut(4).enumerate() {
                let x = (i as u32) % w;
                let y = (i as u32) / w;
                let c = if ((x / 32) + (y / 32)) % 2 == 0 { 0x00_40_40_40 } else { 0x00_60_60_60 };
                px.copy_from_slice(&(c + tint).to_le_bytes());
            }
            let surface = self.window.wl_surface();
            if let Some(vp) = &self.viewport {
                vp.set_destination(self.logical.0 as i32, self.logical.1 as i32);
            }
            buffer.attach_to(surface).expect("attach");
            surface.damage_buffer(0, 0, w as i32, h as i32);
            surface.commit();
            self.buffer = Some(buffer);
        }

        /// Draw one of a few cursor shapes into the cursor surface (stand-in for a forwarded
        /// Windows cursor). Returns the hotspot.
        fn update_cursor_image(&mut self) -> (i32, i32) {
            let s = CURSOR_SIZE;
            let (buffer, canvas) = self
                .pool
                .create_buffer(s, s, s * 4, wl_shm::Format::Argb8888)
                .expect("cursor buffer");
            let shape = self.cursor_shape % 3;
            for (i, px) in canvas.chunks_exact_mut(4).enumerate() {
                let x = (i as i32) % s;
                let y = (i as i32) / s;
                let on = match shape {
                    // Arrow
                    0 => x <= y && x + y / 2 < 20 && y < 26,
                    // Crosshair
                    1 => (x == s / 2 || y == s / 2) && (x - s / 2).abs() + (y - s / 2).abs() > 3,
                    // I-beam
                    _ => (x == s / 2 && y > 3 && y < s - 4) || ((y == 4 || y == s - 5) && (x - s / 2).abs() < 5),
                };
                let argb: u32 = if on { 0xff_ff_ff_ff } else { 0x00_00_00_00 };
                px.copy_from_slice(&argb.to_le_bytes());
            }
            buffer.attach_to(&self.cursor_surface).expect("attach cursor");
            self.cursor_surface.damage_buffer(0, 0, s, s);
            self.cursor_surface.commit();
            std::mem::forget(buffer); // keep alive for the spike's lifetime
            match shape {
                0 => (0, 0),
                _ => (s / 2, s / 2),
            }
        }

        fn apply_cursor(&mut self) {
            let Some(pointer) = self.pointer.clone() else { return };
            if self.game_mode {
                pointer.set_cursor(self.enter_serial, None, 0, 0);
            } else {
                let (hx, hy) = self.update_cursor_image();
                pointer.set_cursor(self.enter_serial, Some(&self.cursor_surface), hx, hy);
            }
        }

        fn set_game_mode(&mut self, on: bool, qh: &QueueHandle<Self>) {
            if on == self.game_mode {
                return;
            }
            self.game_mode = on;
            if on {
                let (Some(pointer), Ok(_)) = (&self.pointer, self.constraints_state.bound_global())
                else {
                    println!("[game] pointer constraints unavailable!");
                    return;
                };
                let lock = self
                    .constraints_state
                    .lock_pointer(
                        self.window.wl_surface(),
                        pointer,
                        None,
                        zwp_pointer_constraints_v1::Lifetime::Persistent,
                        qh,
                    )
                    .expect("lock_pointer");
                self.lock = Some(lock);
                self.rel = RelStats::default();
                println!("[game] ON: requested pointer lock (persistent)");
            } else {
                if let Some(lock) = self.lock.take() {
                    lock.destroy();
                }
                self.locked_active = false;
                println!("[game] OFF: absolute mode");
            }
            self.apply_cursor();
            self.draw();
        }
    }

    impl CompositorHandler for App {
        fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, f: i32) {
            if self._fractional.is_none() {
                self.scale120 = f as u32 * 120;
                self.report_size();
            }
        }
        fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
        fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
        fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
        fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    }

    impl OutputHandler for App {
        fn output_state(&mut self) -> &mut OutputState {
            &mut self.output_state
        }
        fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
        fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
        fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    }

    impl WindowHandler for App {
        fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
            self.exit = true;
        }
        fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window, c: WindowConfigure, _: u32) {
            let w = c.new_size.0.map(|v| v.get()).unwrap_or(self.logical.0);
            let h = c.new_size.1.map(|v| v.get()).unwrap_or(self.logical.1);
            let changed = (w, h) != self.logical || !self.configured;
            self.logical = (w, h);
            self.configured = true;
            if changed {
                self.report_size();
            }
            self.draw();
        }
    }

    impl SeatHandler for App {
        fn seat_state(&mut self) -> &mut SeatState {
            &mut self.seat_state
        }
        fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
        fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability) {
            if cap == Capability::Pointer && self.pointer.is_none() {
                let pointer = self.seat_state.get_pointer(qh, &seat).expect("pointer");
                self.relative = self.relative_state.get_relative_pointer(&pointer, qh).ok();
                println!("[seat] pointer ready, relative-pointer: {}", self.relative.is_some());
                self.pointer = Some(pointer);
            }
            if cap == Capability::Keyboard && self.keyboard.is_none() {
                self.keyboard = Some(seat.get_keyboard(qh, ()));
                println!("[seat] keyboard ready (raw evdev codes, no xkb)");
            }
        }
        fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, cap: Capability) {
            if cap == Capability::Pointer {
                if let Some(p) = self.pointer.take() {
                    p.release();
                }
            }
        }
        fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    }

    impl PointerHandler for App {
        fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
            for ev in events {
                match ev.kind {
                    PointerEventKind::Enter { serial } => {
                        self.enter_serial = serial;
                        println!("[pointer] enter at {:.1},{:.1}", ev.position.0, ev.position.1);
                        self.apply_cursor();
                    }
                    PointerEventKind::Leave { .. } => println!("[pointer] leave"),
                    PointerEventKind::Motion { time } => {
                        if !self.game_mode && self.last_abs_print.elapsed() > Duration::from_millis(100) {
                            let nx = (ev.position.0 / self.logical.0 as f64).clamp(0.0, 1.0);
                            let ny = (ev.position.1 / self.logical.1 as f64).clamp(0.0, 1.0);
                            println!(
                                "[abs] t={time}ms surface {:.1},{:.1} -> remote u16 {},{}",
                                ev.position.0,
                                ev.position.1,
                                (nx * 65535.0) as u16,
                                (ny * 65535.0) as u16
                            );
                            self.last_abs_print = Instant::now();
                        }
                    }
                    PointerEventKind::Press { button, .. } => println!("[pointer] press button {button:#x}"),
                    PointerEventKind::Release { button, .. } => println!("[pointer] release button {button:#x}"),
                    PointerEventKind::Axis { ref horizontal, ref vertical, .. } => println!(
                        "[pointer] axis v={:.2} (v120 {}) h={:.2} (v120 {})",
                        vertical.absolute, vertical.value120, horizontal.absolute, horizontal.value120
                    ),
                }
            }
        }
    }

    impl PointerConstraintsHandler for App {
        fn confined(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1, _: &wl_surface::WlSurface, _: &wl_pointer::WlPointer) {}
        fn unconfined(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1, _: &wl_surface::WlSurface, _: &wl_pointer::WlPointer) {}
        fn locked(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_locked_pointer_v1::ZwpLockedPointerV1, _: &wl_surface::WlSurface, _: &wl_pointer::WlPointer) {
            self.locked_active = true;
            println!("[game] compositor: pointer LOCKED");
        }
        fn unlocked(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_locked_pointer_v1::ZwpLockedPointerV1, _: &wl_surface::WlSurface, _: &wl_pointer::WlPointer) {
            self.locked_active = false;
            println!("[game] compositor: pointer UNLOCKED (focus lost?) – persistent lock will re-engage on refocus");
        }
    }

    impl RelativePointerHandler for App {
        fn relative_pointer_motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_relative_pointer_v1::ZwpRelativePointerV1, _: &wl_pointer::WlPointer, ev: RelativeMotionEvent) {
            if !self.game_mode {
                return;
            }
            let r = &mut self.rel;
            let start = *r.window_start.get_or_insert_with(Instant::now);
            r.events += 1;
            r.sum_accel.0 += ev.delta.0;
            r.sum_accel.1 += ev.delta.1;
            r.sum_raw.0 += ev.delta_unaccel.0;
            r.sum_raw.1 += ev.delta_unaccel.1;
            if let Some(prev) = r.last_utime {
                let dt = ev.utime.saturating_sub(prev);
                r.min_dt_us = if r.min_dt_us == 0 { dt } else { r.min_dt_us.min(dt) };
                r.max_dt_us = r.max_dt_us.max(dt);
            }
            r.last_utime = Some(ev.utime);
            if start.elapsed() >= Duration::from_secs(1) {
                println!(
                    "[rel] {:>4} ev/s | raw (unaccel) sum {:>7.1},{:>7.1} | accel sum {:>7.1},{:>7.1} | event dt min {}µs max {}µs | locked={}",
                    r.events, r.sum_raw.0, r.sum_raw.1, r.sum_accel.0, r.sum_accel.1, r.min_dt_us, r.max_dt_us, self.locked_active
                );
                self.rel = RelStats::default();
            }
        }
    }

    impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
        fn event(app: &mut Self, _: &wl_keyboard::WlKeyboard, ev: wl_keyboard::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
            match ev {
                wl_keyboard::Event::Keymap { .. } => {} // fd is closed on drop
                wl_keyboard::Event::Enter { keys, .. } => {
                    println!("[kbd] focus enter ({} keys already held)", keys.len() / 4);
                }
                wl_keyboard::Event::Leave { .. } => {
                    println!("[kbd] focus leave -> a real client must send ReleaseAll to the host here");
                }
                wl_keyboard::Event::Key { key, state, time, .. } => {
                    let down = matches!(state, WEnum::Value(wl_keyboard::KeyState::Pressed));
                    println!("[kbd] {} evdev {key:>3} t={time}ms", if down { "press  " } else { "release" });
                    if !down {
                        return;
                    }
                    match key {
                        KEY_G => {
                            let on = !app.game_mode;
                            app.set_game_mode(on, qh);
                        }
                        KEY_ESC => app.set_game_mode(false, qh),
                        KEY_C => {
                            app.cursor_shape += 1;
                            app.apply_cursor();
                            println!("[cursor] shape -> {}", app.cursor_shape % 3);
                        }
                        KEY_Q => app.exit = true,
                        _ => {}
                    }
                }
                wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                    if mods_depressed != 0 {
                        println!("[kbd] modifiers depressed mask {mods_depressed:#x}");
                    }
                }
                _ => {}
            }
        }
    }

    impl ShmHandler for App {
        fn shm_state(&mut self) -> &mut Shm {
            &mut self.shm
        }
    }

    impl ProvidesRegistryState for App {
        fn registry(&mut self) -> &mut RegistryState {
            &mut self.registry_state
        }
        registry_handlers![OutputState, SeatState];
    }

    delegate_registry!(App);
    smithay_client_toolkit::delegate_dispatch2!(App);

    // --- protocols SCTK does not wrap ----------------------------------------------------------

    impl Dispatch<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, ()> for App {
        fn event(_: &mut Self, _: &wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, _: wp_fractional_scale_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }

    impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for App {
        fn event(app: &mut Self, _: &wp_fractional_scale_v1::WpFractionalScaleV1, ev: wp_fractional_scale_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            if let wp_fractional_scale_v1::Event::PreferredScale { scale } = ev {
                if scale != app.scale120 {
                    app.scale120 = scale;
                    app.report_size();
                    app.draw();
                }
            }
        }
    }

    impl Dispatch<wp_viewporter::WpViewporter, ()> for App {
        fn event(_: &mut Self, _: &wp_viewporter::WpViewporter, _: wp_viewporter::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }

    impl Dispatch<wp_viewport::WpViewport, ()> for App {
        fn event(_: &mut Self, _: &wp_viewport::WpViewport, _: wp_viewport::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }

    impl Dispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()> for App {
        fn event(_: &mut Self, _: &wp_tearing_control_manager_v1::WpTearingControlManagerV1, _: wp_tearing_control_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }

    impl Dispatch<wp_tearing_control_v1::WpTearingControlV1, ()> for App {
        fn event(_: &mut Self, _: &wp_tearing_control_v1::WpTearingControlV1, _: wp_tearing_control_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
}
