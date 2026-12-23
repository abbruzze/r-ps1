use super::{CDOperation, GUIEvent, MouseAccumulator};
use super::{EmuStarter, GPUFrameBuffer, PS1Event, Renderer};
use crate::core::cdrom::Region;
use crate::core::config::{Config, ControllerType, HostKey, HostKeyModifier};
use crate::core::controllers::ControllerButton;
use crate::core::emu::EMU_NAME;
use crate::core::emu::EMU_VERSION;
use crate::renderer::text_renderer::TextRenderer;
use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use gilrs::{Event, EventType, Gilrs};
use pixels::{Pixels, PixelsBuilder, SurfaceTexture, wgpu};
use std::collections::HashMap;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Instant;
use tracing::{debug, error, info};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{DeviceEvent, DeviceId, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, Icon, Window, WindowId};

static ICON_PNG: &[u8] = include_bytes!("../../resources/r-ps1_icon_32x32.png");
static SPLASH_PNG: &[u8] = include_bytes!("../../resources/r-ps1_splash.png");

const DEFAULT_SCALE: f64 = 1.25;
const DEFAULT_WIDTH: usize = (640.0 * DEFAULT_SCALE) as usize;
const DEFAULT_HEIGHT: usize = (480.0 * DEFAULT_SCALE) as usize;

const FONT_SIZE: f32 = 14.0;

const FPS_PERIOD_MILLIS: u128 = 600;

const MESSAGE_FPS_1_SEC : usize = 60;

pub struct GPUPixelsRenderer {
    event_proxy: EventLoopProxy<PS1Event>,
    mouse_acc: Arc<MouseAccumulator>,
}

impl GPUPixelsRenderer {
    pub fn new(event_proxy: EventLoopProxy<PS1Event>, mouse_acc:Arc<MouseAccumulator>) -> Self {
        Self { event_proxy, mouse_acc }
    }
}

impl Renderer for GPUPixelsRenderer {
    fn set_splash_screen(&mut self) {
        let _ = self.event_proxy.send_event(PS1Event::SplashScreen);
    }
    fn render_frame(&mut self, frame: GPUFrameBuffer,last_performance:u16) {
        let _ = self.event_proxy.send_event(PS1Event::NewFrame(frame, last_performance));
    }
    fn set_warp_mode(&mut self,enabled:bool) {
        let _ = self.event_proxy.send_event(PS1Event::WarpMode(enabled));
    }
    fn set_paused(&mut self,paused:bool) {
        let _ = self.event_proxy.send_event(PS1Event::Paused(paused));
    }
    fn set_last_cd_access(&mut self, access: CDOperation) {
        let _ = self.event_proxy.send_event(PS1Event::CDROMAccess(access));
    }
    fn shutdown(&mut self) {
        let _ = self.event_proxy.send_event(PS1Event::Shutdown);
    }
    fn set_region(&mut self,region:Region) {
        let _ = self.event_proxy.send_event(PS1Event::SetRegion(region));
    }
    fn set_audio_mute(&mut self,mute:bool) {
        let _ = self.event_proxy.send_event(PS1Event::AudioMute(mute));
    }
    fn get_mouse_accumulator(&self) -> Arc<MouseAccumulator> {
        Arc::clone(&self.mouse_acc)
    }
    fn message(&mut self,text:&str,duration_sec: usize,is_error:bool) {
        let _ = self.event_proxy.send_event(PS1Event::Message(text.to_string(), duration_sec,is_error));
    }
}

pub fn run_loop(start:EmuStarter<GPUPixelsRenderer>,config:Config) {
    let event_loop = EventLoop::<PS1Event>::with_user_event()
        .build()
        .unwrap();

    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();

    let (gui_event_tx, gui_event_rx) = mpsc::channel::<GUIEvent>();
    let usb_event_tx = gui_event_tx.clone();
    let usb_config = config.clone();
    let emu_config = config.clone();

    let mouse_acc = MouseAccumulator::new();
    let mouse_acc_proxy = mouse_acc.clone();

    thread::spawn(move || start(GPUPixelsRenderer::new(proxy,mouse_acc),gui_event_rx,emu_config));
    if config.controllers.controller_1.attach_to_usb || config.controllers.controller_2.attach_to_usb {
        thread::spawn(move || usb_controller_loop(usb_config, usb_event_tx));
    }
    else {
        info!("USB controller loop disabled");
    }

    // start gui
    let mut gui = PixelsRenderer::new(gui_event_tx, config,mouse_acc_proxy);
    event_loop.run_app(&mut gui).unwrap();
}

struct USBDirections {
    left: bool,
    right: bool,
    up: bool,
    down: bool,
    resolution: f32,
}

impl USBDirections {
    pub fn new(resolution:f32) -> Self {
        Self {
            left: false,
            right: false,
            up: false,
            down: false,
            resolution,
        }
    }
    pub fn left_right_changed(&mut self,value:f32,gui_event_tx:&mpsc::Sender<GUIEvent>,controller_id:usize) {
        let left = value <= -self.resolution;
        let right = value >= self.resolution;

        if self.left != left {
            self.left = left;
            let _ = gui_event_tx.send(GUIEvent::Controller(controller_id, ControllerButton::Left, left));
        }
        if self.right != right {
            self.right = right;
            let _ = gui_event_tx.send(GUIEvent::Controller(controller_id, ControllerButton::Right, right));
        }
    }
    pub fn up_down_changed(&mut self,value:f32,gui_event_tx:&mpsc::Sender<GUIEvent>,controller_id:usize) {
        let down = value <= -self.resolution;
        let up = value >= self.resolution;

        if self.up != up {
            self.up = up;
            let _ = gui_event_tx.send(GUIEvent::Controller(controller_id, ControllerButton::Up, up));
        }
        if self.down != down {
            self.down = down;
            let _ = gui_event_tx.send(GUIEvent::Controller(controller_id, ControllerButton::Down, down));
        }
    }
}

fn usb_controller_loop(config:Config,gui_event_tx:mpsc::Sender<GUIEvent>) {
    let mut gilrs = match Gilrs::new() {
        Ok(gilrs) => {
            gilrs
        }
        Err(e) => {
            error!("Gilrs error: {}", e);
            return;
        }
    };

    let usb_buttons_map : HashMap<gilrs::Button,ControllerButton> = HashMap::from([
        (gilrs::Button::South,ControllerButton::Cross),
        (gilrs::Button::North,ControllerButton::Triangle),
        (gilrs::Button::East,ControllerButton::Circle),
        (gilrs::Button::West,ControllerButton::Square),
        (gilrs::Button::LeftTrigger,ControllerButton::L1),
        (gilrs::Button::LeftTrigger2,ControllerButton::L2),
        (gilrs::Button::RightTrigger,ControllerButton::R1),
        (gilrs::Button::RightTrigger2,ControllerButton::R2),
        (gilrs::Button::Start,ControllerButton::Start),
        (gilrs::Button::Select,ControllerButton::Select),
    ]);

    let mut directions = USBDirections::new(config.controllers.usb_direction_resolution);

    info!("Starting USB controller loop ...");

    let dpad_2_axis_button = |button:gilrs::Button| {
        match button {
            gilrs::Button::DPadLeft => Some(ControllerButton::Left),
            gilrs::Button::DPadRight => Some(ControllerButton::Right),
            gilrs::Button::DPadUp => Some(ControllerButton::Up),
            gilrs::Button::DPadDown => Some(ControllerButton::Down),
            _ => None,
        }
    };

    let mut controller_ids = [-1,-1];
    let c1_usb_enabled = config.controllers.controller_1.attach_to_usb;
    let c2_usb_enabled = config.controllers.controller_2.attach_to_usb;

    loop {
        while let Some(Event { id, event, time, .. }) = gilrs.next_event_blocking(Some(std::time::Duration::from_secs(1))) {
            debug!("{:?} New event from {}: {:?}", time, id, event);
            let id : usize = id.into();
            if controller_ids[0] == -1 && c1_usb_enabled && controller_ids[1] != id as i32 {
                controller_ids[0] = id as i32;
                info!("Controller #0 assigned to gamepad #{id}");
            }
            else if controller_ids[1] == -1 && c2_usb_enabled && controller_ids[0] != id as i32 {
                controller_ids[1] = id as i32;
                info!("Controller #1 assigned to gamepad #{id}");
            }
            let controller_id = if controller_ids[0] == id as i32 { 0 } else { 1 };

            match event {
                EventType::Connected => {
                    info!("New gamepad #{} connected", id);
                }
                EventType::Disconnected => {
                    if controller_ids[0] == id as i32 {
                        controller_ids[0] = -1;
                        info!("Gamepad #{} disconnected from controller #0", id);
                    }
                    else if controller_ids[1] == id as i32 {
                        controller_ids[1] = -1;
                        info!("Gamepad #{} disconnected from controller #1", id);
                    }
                }
                EventType::ButtonPressed(button,_code) => {
                    match usb_buttons_map.get(&button) {
                        Some(button) => {
                            let _ = gui_event_tx.send(GUIEvent::Controller(controller_id, *button, true));
                        }
                        None => {
                            match dpad_2_axis_button(button) {
                                Some(button) => {
                                    let _ = gui_event_tx.send(GUIEvent::Controller(controller_id, button, true));
                                }
                                None => {}
                            }
                        }
                    }
                }
                EventType::ButtonReleased(button,_code) => {
                    match usb_buttons_map.get(&button) {
                        Some(button) => {
                            let _ = gui_event_tx.send(GUIEvent::Controller(controller_id, *button, false));
                        }
                        None => {
                            match dpad_2_axis_button(button) {
                                Some(button) => {
                                    let _ = gui_event_tx.send(GUIEvent::Controller(controller_id, button, false));
                                }
                                None => {}
                            }
                        }
                    }
                }
                EventType::AxisChanged(axis,value,_code) => {
                    match axis {
                        gilrs::Axis::LeftStickX | gilrs::Axis::RightStickX=> {
                            directions.left_right_changed(value,&gui_event_tx,controller_id);
                        }
                        gilrs::Axis::LeftStickY | gilrs::Axis::RightStickY=> {
                           directions.up_down_changed(value,&gui_event_tx,controller_id);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Clone)]
struct Message {
    text: String,
    color: [u8; 4],
    fps_counter: usize,
}

impl Message {
    pub fn new(text:String, color:[u8; 4], fps_counter:usize) -> Self {
        Self {
            text,
            color,
            fps_counter,
        }
    }
    pub fn decrease_fps(&mut self) -> usize {
        self.fps_counter = self.fps_counter.saturating_sub(1);
        self.fps_counter
    }
}

struct PixelsRenderer {
    window: Option<&'static Window>,
    pixels: Option<Pixels<'static>>,
    pixels_dimension: (u32,u32),
    width: usize,
    height: usize,
    visible_width: usize,
    visible_height: usize,
    fps_last: Instant,
    fps_frames: u32,
    gui_event_tx: mpsc::Sender<GUIEvent>,
    config: Config,
    warp_mode: bool,
    audio_muted:bool,
    paused: bool,
    debug_mode: bool,
    last_performance: u16,
    last_cd_access: Option<CDOperation>,
    disc_name: Option<String>,
    disc_unzipping: Option<String>,
    region: Region,
    pending_region_change: Option<Region>,
    image_resizer: Resizer,
    image_resizer_options: ResizeOptions,
    resize_adjust_pending: bool,
    last_window_size: Option<PhysicalSize<u32>>,
    iconified: bool,
    full_screen: bool,
    key_modifiers : ModifiersState,
    // host key combination sent when each physical key was pressed: its release must release the same combination
    pressed_keys: HashMap<KeyCode,HostKey>,
    text_renderer: TextRenderer,
    mouse_acc: Arc<MouseAccumulator>,
    mouse_enabled: bool,
    messages: Vec<Message>,
}

impl PixelsRenderer {
    pub fn new(gui_event_tx: mpsc::Sender<GUIEvent>,config: Config, mouse_acc: Arc<MouseAccumulator>) -> Self {
        let mut renderer = Self {
            window: None,
            pixels: None,
            pixels_dimension: (0,0),
            width : DEFAULT_WIDTH,
            height : DEFAULT_HEIGHT,
            visible_width: 0,
            visible_height: 0,
            fps_last: Instant::now(),
            fps_frames: 0,
            gui_event_tx,
            config,
            warp_mode: false,
            audio_muted: false,
            paused: false,
            debug_mode: false,
            last_performance: 0,
            last_cd_access: None,
            disc_name: None,
            disc_unzipping: None,
            region: Region::USA,
            pending_region_change: None,
            image_resizer: Resizer::new(),
            image_resizer_options: ResizeOptions::new(),
            resize_adjust_pending: false,
            last_window_size: None,
            iconified: false,
            full_screen: false,
            key_modifiers: ModifiersState::default(),
            pressed_keys: HashMap::new(),
            text_renderer: TextRenderer::new(),
            mouse_acc: mouse_acc.clone(),
            mouse_enabled: false,
            messages: Vec::new(),
        };

        renderer.full_screen = renderer.config.gpu_config.start_full_screen;
        renderer.mouse_enabled = matches!(renderer.config.controllers.controller_1.controller_type,ControllerType::Mouse) || matches!(renderer.config.controllers.controller_2.controller_type,ControllerType::Mouse);

        if let Some(renderer_type) = renderer.config.gpu_config.rendering_type.as_ref() {
            match renderer_type.to_uppercase().as_str() {
                "NEAREST" => {
                    renderer.image_resizer_options = renderer.image_resizer_options.resize_alg(ResizeAlg::Nearest);
                }
                "BOX" => {
                    renderer.image_resizer_options = renderer.image_resizer_options.resize_alg(ResizeAlg::Convolution(FilterType::Box));
                }
                "BILINEAR" => {
                    renderer.image_resizer_options = renderer.image_resizer_options.resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
                }
                "HAMMING" => {
                    renderer.image_resizer_options = renderer.image_resizer_options.resize_alg(ResizeAlg::Convolution(FilterType::Hamming));
                }
                "BICUBIC" => {
                    renderer.image_resizer_options = renderer.image_resizer_options.resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom));
                }
                "MITCHELL" => {
                    renderer.image_resizer_options = renderer.image_resizer_options.resize_alg(ResizeAlg::Convolution(FilterType::Mitchell));
                }
                "GAUSSIAN" => {
                    renderer.image_resizer_options = renderer.image_resizer_options.resize_alg(ResizeAlg::Convolution(FilterType::Gaussian));
                }
                "LANCZOS3" => {
                    renderer.image_resizer_options = renderer.image_resizer_options.resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
                }
                _ => {
                    error!("Unrecognized rendering type: {}",renderer_type);
                }
            }
        }
        else {
            renderer.image_resizer_options = renderer.image_resizer_options.resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
        }

        info!("Rendering options set to {:?}",renderer.image_resizer_options.algorithm);

        renderer
    }

    fn update_fps(&mut self,update_now:bool) {
        self.fps_frames += 1;
        let duration = self.fps_last.elapsed().as_millis();
        if duration >= FPS_PERIOD_MILLIS || update_now || self.warp_mode {
            let fps = (self.fps_frames as f64 / (duration as f64 / 1000.0)).ceil();
            if let Some(window) = self.window {
                let mut cd_info = String::from("");
                if self.config.cdrom_config.show_cdrom_access {
                    cd_info = match &self.last_cd_access {
                        Some(access) => {
                            match access {
                                CDOperation::Reading(time) => {
                                    format!("[CD R {:02}:{:02}]",time.m(),time.s())
                                },
                                CDOperation::Playing(time) => {
                                    format!("[CD P {:02}:{:02}]",time.m(),time.s())
                                }
                                CDOperation::Idle => {
                                    String::from("")
                                }
                                _ => String::from("")
                            }
                        }
                        None => String::from("")
                    };
                }
                let mut message : Vec<(String,[u8;4])> = vec![];
                const WHITE_COLOR: [u8; 4] = [255,255,255,255];
                let disc_name = self.disc_name.clone().unwrap_or_else(|| String::from(""));

                if let Some(unzipping) = &self.disc_unzipping {
                    window.set_title(&format!("{} v.{} - Unzipping disc {} ...",EMU_NAME,EMU_VERSION,unzipping));
                    message.push((format!("Unzipping disc {} ...",unzipping),WHITE_COLOR));
                }
                else if self.warp_mode || self.paused || self.debug_mode  || self.audio_muted {
                    let mut info = String::new();
                    if self.warp_mode {
                        info.push_str(" (warp mode)");
                        message.push(("Warp mode ...".to_string(),WHITE_COLOR));
                    }
                    if self.paused {
                        info.push_str(" (paused)");
                        message.push(("Paused".to_uppercase(),WHITE_COLOR));
                    }
                    if self.debug_mode {
                        info.push_str(" (debug mode)");
                    }
                    if self.audio_muted {
                        info.push_str(" (muted)");
                    }
                    window.set_title(&format!("{} v.{} - ({:?}) FPS: {:3}{info} CPU: {:3}% [{}x{}] {cd_info} / {disc_name}",EMU_NAME,EMU_VERSION,self.region,fps,self.last_performance,self.visible_width,self.visible_height));
                }
                else {
                    window.set_title(&format!("{} v.{} - ({:?}) FPS: {:3} CPU: {:3}% [{}x{}] {cd_info} / {disc_name}",EMU_NAME,EMU_VERSION,self.region,fps,self.last_performance,self.visible_width,self.visible_height));
                }

                for msg in self.messages.iter() {
                    message.push((msg.text.clone(),msg.color));
                }

                if message.len() > 0 && let Some(pixels) = self.pixels.as_mut() && let Some(window) = self.window {
                    let buffer = pixels.frame_mut();
                    let window_size = window.inner_size();
                    let font_size = window_size.width as f32 / DEFAULT_WIDTH as f32 * FONT_SIZE;
                    let mut y = (self.pixels_dimension.1 - font_size as u32) as i32;
                    for (msg,color) in message.iter() {
                        self.text_renderer.draw_text(buffer,self.pixels_dimension.0,msg,10,y,font_size,*color);
                        y -= (font_size * 1.5) as i32;
                    }

                    pixels.render().unwrap();
                }
            }

            self.fps_frames = 0;
            self.fps_last = Instant::now();
        }
    }

    fn get_adjusted_image_size_4_3(window_size:PhysicalSize<u32>) -> (u32, u32) {
        let window_aspect = window_size.width as f32 / window_size.height as f32;
        let target_aspect = 4.0 / 3.0;

        if window_aspect > target_aspect {
            // bande laterali
            let h = window_size.height;
            let w = (h as f32 * target_aspect) as u32;
            (w, h)
        } else {
            // bande sopra/sotto
            let w = window_size.width;
            let h = (w as f32 / target_aspect) as u32;
            (w, h)
        }
    }

    fn new_frame(&mut self, frame: &GPUFrameBuffer,last_performance:u16) {
        self.last_performance = last_performance;
        if let Some(pixels) = &mut self.pixels {
            self.visible_width = frame.visible_width;
            self.visible_height = frame.visible_height;

            if frame.crt_width != self.width || frame.crt_height != self.height || self.pending_region_change.is_some() || self.resize_adjust_pending {
                self.resize_adjust_pending = false;

                if let Some(region) = self.pending_region_change.take() && self.region != region {
                    info!("Region set to {:?}",region);
                    self.region = region;
                }
                info!("PixelsRenderer: Frame size changed from {}x{} to {}x{}", self.width, self.height, frame.visible_width, frame.visible_height);
                self.width = frame.crt_width;
                self.height = frame.crt_height;

                if self.debug_mode != frame.debug_frame {
                    self.debug_mode = frame.debug_frame;
                    let new_size = if frame.debug_frame {
                        self.last_window_size = Some(self.window.unwrap().inner_size());
                        PhysicalSize::new(self.width as u32, self.height as u32)
                    }
                    else {
                        self.last_window_size.unwrap_or(PhysicalSize::new(DEFAULT_WIDTH as u32, DEFAULT_HEIGHT as u32))
                    };
                    let _ = self.window.unwrap().request_inner_size(new_size);
                }

                let window_size = self.window.unwrap().inner_size();
                let (adjusted_width,adjusted_height) = if self.debug_mode {
                    (window_size.width,window_size.height)
                } else {
                    Self::get_adjusted_image_size_4_3(window_size)
                };

                if pixels.resize_buffer(adjusted_width, adjusted_height).is_err() {
                    println!("Pixels buffer resize error");
                    return;
                }
                else {
                    self.pixels_dimension = (adjusted_width,adjusted_height);
                }

                pixels.resize_surface(window_size.width, window_size.height).unwrap();
            }

            let image_src = Image::from_vec_u8(self.width as u32, self.height as u32, frame.frame.as_ref().clone(), PixelType::U8x4).unwrap();
            let window_size = self.window.unwrap().inner_size();
            let (adjusted_width,adjusted_height) = if self.debug_mode {
                (window_size.width,window_size.height)
            } else {
                Self::get_adjusted_image_size_4_3(window_size)
            };
            let mut image_dst = Image::new(adjusted_width, adjusted_height, PixelType::U8x4);
            self.image_resizer.resize(&image_src,&mut image_dst,&self.image_resizer_options).unwrap();
            let resized_buffer = image_dst.buffer();

            let frame_buffer = pixels.frame_mut();
            if resized_buffer.len() == frame_buffer.len() {
                frame_buffer.copy_from_slice(resized_buffer);
            }
            else {
                self.resize_adjust_pending = true;
            }

            if pixels.render().is_err() {
                println!("Pixels render error");
            }
            self.messages.retain_mut(|msg| msg.decrease_fps() > 0);
            self.update_fps(self.messages.len() > 0);
            self.window.unwrap().request_redraw();
        }
    }

    fn set_splash_screen(&mut self) {
        if let Some(window) = self.window.as_ref() && let Some(pixels) = self.pixels.as_mut() {
            let window_size = window.inner_size();
            let image_src = image::load_from_memory(SPLASH_PNG).unwrap();
            let splash_image = image_src.resize(window_size.width, window_size.height, image::imageops::FilterType::Nearest);
            pixels.resize_buffer(splash_image.width(), splash_image.height()).unwrap();
            self.pixels_dimension = (splash_image.width(),splash_image.height());
            let frame_buffer = pixels.frame_mut();
            frame_buffer.copy_from_slice(&splash_image.to_rgba8().into_raw());
        }
    }

    /// Sends the press/release of the controller button mapped to `hostkey`, if any
    fn send_controller_key(&self, hostkey: &HostKey, pressed: bool) {
        if let Some(map_key) = self.config.controllers.controller_1.controller_keymap.as_ref() && let Some(button) = map_key.map_key(hostkey) {
            let _ = self.gui_event_tx.send(GUIEvent::Controller(0, button, pressed));
        }
        else if let Some(map_key) = self.config.controllers.controller_2.controller_keymap.as_ref() && let Some(button) = map_key.map_key(hostkey) {
            let _ = self.gui_event_tx.send(GUIEvent::Controller(1, button, pressed));
        }
    }

    fn add_message(&mut self, message: String, color: [u8;4],fps_wait:usize) {
        self.messages.push(Message::new(message,color,fps_wait));
    }
}

impl ApplicationHandler<PS1Event> for PixelsRenderer {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let image = image::load_from_memory(ICON_PNG).unwrap();
        let image_raw = image.to_rgba8().into_raw();
        let icon = Icon::from_rgba(image_raw, image.width(),image.height()).unwrap();

        let window_attrs = Window::default_attributes()
            .with_title(format!("{} - Starting up ...",EMU_NAME))
            .with_inner_size(winit::dpi::LogicalSize::new(
                self.width as u32,
                self.height as u32,
            ))
            .with_window_icon(Some(icon))
            .with_resizable(true);

        let window = event_loop.create_window(window_attrs).expect("Cannot initialize main window");
        let window_ref: &'static Window = Box::leak(Box::new(window));

        if self.mouse_enabled {
            window_ref.set_cursor_visible(false);
            window_ref.set_cursor_grab(CursorGrabMode::Locked).or_else(|_e| window_ref.set_cursor_grab(CursorGrabMode::Confined)).unwrap();
            info!("Mouse enabled: hiding cursor and confining it inside window ...");
        }

        if self.full_screen {
            window_ref.set_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        else {
            if let Some(monitor) = window_ref.current_monitor() {
                let monitor_size = monitor.size();
                let window_size = window_ref.outer_size();

                let x = (monitor_size.width as i32 - window_size.width as i32) / 2;
                let y = (monitor_size.height as i32 - window_size.height as i32) / 2;

                window_ref.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
            }
        }

        // Crea pixels
        let window_size = window_ref.inner_size();
        let surface_texture = SurfaceTexture::new(window_size.width, window_size.height,window_ref);
        let mut builder = PixelsBuilder::new(window_size.width, window_size.height, surface_texture);
        builder = builder.request_adapter_options(wgpu::RequestAdapterOptions {
            // 1 - GPU: Pick one or the other
            //power_preference: wgpu::PowerPreference::LowPower,
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        });
        let mut pixels = builder.build().expect("Cannot create pixels canvas");
        pixels.set_present_mode(wgpu::PresentMode::Immediate); // can be changed to Fifo for VSync
        pixels.frame_mut().fill(0);

        self.window = Some(window_ref);
        self.pixels = Some(pixels);

        self.set_splash_screen();

        let frame_buffer = self.pixels.as_mut().unwrap().frame_mut();

        // draw version
        let font_size = window_size.width as f32 / DEFAULT_WIDTH as f32 * FONT_SIZE;
        self.text_renderer.draw_text(frame_buffer,self.pixels_dimension.0,format!("Welcome to {} version {}",EMU_NAME,EMU_VERSION).as_str(),10,(self.pixels_dimension.1 - font_size as u32) as i32,font_size,[255,255,255,255]);

        self.pixels.as_ref().unwrap().render().unwrap();

        // Init FPS timer
        self.fps_last = Instant::now();
        self.fps_frames = 0;

        window_ref.request_redraw();

        let _ = self.gui_event_tx.send(GUIEvent::Ready);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: PS1Event) {
        match event {
            PS1Event::SplashScreen => {
                self.set_splash_screen();
                if let Some(pixels) = &mut self.pixels {
                    pixels.render().unwrap();
                    self.window.unwrap().request_redraw();
                }
            }
            PS1Event::NewFrame(frame, last_performance) => {
                if !self.iconified {
                    self.new_frame(&frame, last_performance);
                }
            }
            PS1Event::WarpMode(on) => {
                self.warp_mode = on;
            }
            PS1Event::Paused(paused) => {
                self.paused = paused;
                self.update_fps(true);
            }
            PS1Event::CDROMAccess(access) => {
                match access {
                    CDOperation::DiscUnzippingStop => {
                        self.disc_unzipping = None;
                        self.update_fps(true);
                    }
                    CDOperation::DiscUnzippingStart(name) => {
                        self.disc_unzipping = Some(name);
                        self.update_fps(true);
                    }
                    CDOperation::DiscLoading(name) => {
                        self.disc_name = Some(name);
                        self.disc_unzipping = None;
                    }
                    _ => {
                        self.last_cd_access = Some(access);
                    }
                }
            }
            PS1Event::Shutdown => {
                info!("Shutting down GUI ...");
                event_loop.exit();
            }
            PS1Event::SetRegion(region) => {
                self.pending_region_change = Some(region);
            }
            PS1Event::AudioMute(on) => {
                self.audio_muted = on;
            }
            PS1Event::Message(msg, duration_sec, is_error) => {
                self.add_message(msg, if is_error { [255, 0, 0, 255] } else { [255, 255, 255, 255] }, duration_sec * 60);
            }
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _device_id: DeviceId, event: DeviceEvent) {
        match event {
            DeviceEvent::MouseMotion { delta } => {
                if self.mouse_enabled {
                    self.mouse_acc.move_delta(delta.0 as i32, delta.1 as i32);
                }
            }
            _ => {}
        }
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, _window_id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::DroppedFile(file) => {
                let _ = self.gui_event_tx.send(GUIEvent::InsertDisc(file));
            }
            WindowEvent::CloseRequested => {
                let _ = self.gui_event_tx.send(GUIEvent::Shutdown);
            },
            WindowEvent::Resized(new_size) => {
                if new_size.width == 0 || new_size.height == 0 {
                    self.iconified = true;
                    if !self.paused {
                        let _ = self.gui_event_tx.send(GUIEvent::Paused);
                        self.paused = true;
                    }
                }
                else if let Some(pixels) = &mut self.pixels {
                    if self.iconified {
                        self.iconified = false;
                        let _ = self.gui_event_tx.send(GUIEvent::Paused);
                        self.paused = false;
                    }
                    if pixels.resize_surface(new_size.width, new_size.height).is_err() {
                        println!("Pixels surface resize error");
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if self.mouse_enabled {
                    let is_left = matches!(button,MouseButton::Left);
                    if is_left {
                        self.mouse_acc.set_left_button_pressed(state.is_pressed());
                    } else {
                        self.mouse_acc.set_right_button_pressed(state.is_pressed());
                    }
                }
            }
            WindowEvent::ModifiersChanged(new_modifiers) => {
                self.key_modifiers = new_modifiers.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let last_key_pressed = event.state.is_pressed();
                if let PhysicalKey::Code(keycode) = event.physical_key {
                    // ignore modifiers only
                    if keycode == KeyCode::AltLeft || keycode == KeyCode::AltRight || keycode == KeyCode::ShiftLeft || keycode == KeyCode::ShiftRight || keycode == KeyCode::ControlLeft || keycode == KeyCode::ControlRight {
                        return;
                    }
                    // check user commands
                    if !last_key_pressed {
                        match keycode {
                            KeyCode::F1 => { // check warp mode
                                let _ = self.gui_event_tx.send(GUIEvent::WarpMode);
                                return;
                            }
                            KeyCode::Space => { // check pause mode
                                let _ = self.gui_event_tx.send(GUIEvent::Paused);
                                return;
                            }
                            KeyCode::F2 => { // check vram debug mode
                                let _ = self.gui_event_tx.send(GUIEvent::VRAMDebugMode);
                                return;
                            }
                            KeyCode::F3 => { // check mute mode
                                let _ = self.gui_event_tx.send(GUIEvent::Mute);
                                return;
                            }
                            KeyCode::F4 => { // check cheat mode
                                let _ = self.gui_event_tx.send(GUIEvent::Cheat);
                                return;
                            }
                            KeyCode::F10 => { // check fullscreen mode
                                self.full_screen ^= true;
                                if self.full_screen {
                                    self.window.unwrap().set_fullscreen(Some(Fullscreen::Borderless(None)));
                                }
                                else {
                                    self.window.unwrap().set_fullscreen(None);
                                }
                            }
                            KeyCode::Escape if self.full_screen => {
                                self.window.unwrap().set_fullscreen(None);
                                self.full_screen = false;
                            }
                            KeyCode::F5 if self.key_modifiers.alt_key() => {
                                let _ = self.gui_event_tx.send(GUIEvent::Reset(self.key_modifiers.shift_key()));
                                return;
                            }
                            KeyCode::Insert => {
                                let _ = self.gui_event_tx.send(GUIEvent::SnapshotSaveRequest);
                                return;
                            }
                            KeyCode::Backspace => {
                                let _ = self.gui_event_tx.send(GUIEvent::SnapshotLoadRequest);
                                return;
                            }
                            kc if self.key_modifiers.alt_key() => {
                                let slot = match kc {
                                    KeyCode::Digit0 => Some(0u8),
                                    KeyCode::Digit1 => Some(1),
                                    KeyCode::Digit2 => Some(2),
                                    KeyCode::Digit3 => Some(3),
                                    KeyCode::Digit4 => Some(4),
                                    KeyCode::Digit5 => Some(5),
                                    KeyCode::Digit6 => Some(6),
                                    KeyCode::Digit7 => Some(7),
                                    KeyCode::Digit8 => Some(8),
                                    KeyCode::Digit9 => Some(9),
                                    _ => None,
                                };
                                if let Some(s) = slot {
                                    self.add_message(format!("Selected snapshot slot #{}", s),[255,255,255,255],MESSAGE_FPS_1_SEC * 2);
                                    let _ = self.gui_event_tx.send(GUIEvent::SnapshotSlotSelect(s));
                                    return;
                                }
                            }
                            _ => {}
                        }
                    }

                    // check modifiers

                    let modifier = if self.key_modifiers.alt_key() {
                        Some(HostKeyModifier::Alt)
                    } else if self.key_modifiers.shift_key() {
                        Some(HostKeyModifier::Shift)
                    } else if self.key_modifiers.control_key() {
                        Some(HostKeyModifier::Control)
                    } else { None };

                    let hostkey = if last_key_pressed {
                        if event.repeat || self.pressed_keys.contains_key(&keycode) {
                            // autorepeat or key already pressed: nothing new to send
                            return;
                        }
                        let hostkey = HostKey::new(keycode, modifier);
                        self.pressed_keys.insert(keycode, hostkey);
                        hostkey
                    }
                    else {
                        // release exactly the combination sent on press, whatever the current modifiers are
                        match self.pressed_keys.remove(&keycode) {
                            Some(hostkey) => hostkey,
                            None => return,
                        }
                    };

                    self.send_controller_key(&hostkey, last_key_pressed);
                }
            }
            WindowEvent::Focused(false) => {
                // key releases are not delivered while the window is not focused (e.g. Alt+Tab): release all pressed keys
                let pressed : Vec<HostKey> = self.pressed_keys.drain().map(|(_,hostkey)| hostkey).collect();
                for hostkey in pressed {
                    self.send_controller_key(&hostkey, false);
                }
            }
                _ => {}
        }
    }
}