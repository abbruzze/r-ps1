use crate::audio::cpal::CpalAudioDevice;
use crate::audio::{AudioDevice, AudioSample};
use crate::cheats::Cheats;
use crate::core::bios::{Bios, PS1_BIOS_SET};
use crate::core::cdrom::disc::DiscState;
use crate::core::cdrom::{CDOperation, CDRom, Region};
use crate::core::clock::EventType;
use crate::core::clock::{ClockConfig, Event};
use crate::core::config::{Config, ControllerType, RegionPolicyConfig};
use crate::core::controllers::MouseInfo;
use crate::core::cpu::{Cpu, CpuState, disassembler};
use crate::core::debugger::{BreakPoints, DebuggerCommand};
use crate::core::debugger::{DebuggerResponse, RunMode};
use crate::core::dma::{DMAController, DmaCtx};
use crate::core::gpu::{GPU, VideoMode};
use crate::core::interrupt::{IrqHandler, IrqHandlerState};
use crate::core::mdec::MDec;
use crate::core::memory::bus::{Bus, BusState};
use crate::core::memory::{ArrayMemory, BIOS_LEN, Memory, ReadMemoryAccess};
use crate::core::snapshot::{SnapshotAware, SnapshotManager};
use crate::core::spu::{AdpcmInterpolation, Spu};
use crate::core::{Resettable, debugger};
use crate::log::Logger;
use crate::renderer::{GUIEvent, MouseAccumulator, Renderer};
use build_time::build_time_local;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, thread};
use thread::spawn;
use tracing::{error, info, warn};

pub const EMU_NAME : &str = env!("CARGO_PKG_NAME");
pub const EMU_VERSION : &str = env!("CARGO_PKG_VERSION");
pub const EMU_BUILD_DATE_TIME : &str = build_time_local!("%d/%m/%Y %H:%M:%S");

struct Perf {
    last_timestamp: Instant,
    last_cycles: u64,
    initialized: bool,
    duration: Duration,
}

impl Perf {
    pub fn new(duration: Duration) -> Self {
        Self {
            last_timestamp: Instant::now(),
            last_cycles: 0,
            initialized: false,
            duration,
        }
    }

    pub fn reset(&mut self) {
        self.initialized = false;
    }

    pub fn throttle(&mut self,elapsed_cycles:u64,clock_config:&ClockConfig,warp_mode:bool) -> u16 {
        if !self.initialized {
            self.initialized = true;
            self.last_cycles = elapsed_cycles;
            self.last_timestamp = Instant::now();
            return 0;
        }
        let elapsed_micros = self.last_timestamp.elapsed().as_micros() as u64;
        let emulated_micros = (((elapsed_cycles - self.last_cycles) as f64 / clock_config.cpu_hz as f64) * 1_000_000.0) as u64;

        if !warp_mode && emulated_micros > elapsed_micros {
            //println!("Sleeping for {} micros. elapsed={} emulated={}",emulated_micros - elapsed_micros,elapsed_micros,emulated_micros);
            thread::sleep(Duration::from_micros(emulated_micros - elapsed_micros));
        }

        if elapsed_micros > self.duration.as_micros() as u64 {
            self.last_cycles = elapsed_cycles;
            self.last_timestamp = Instant::now();
        }

        ((emulated_micros as f32 / elapsed_micros as f32) * 100.0).ceil() as u16
    }
}

pub struct Emulator {
    cpu: Cpu,
    bus: Bus,
    gpu: Rc<RefCell<GPU>>,
    cdrom: Rc<RefCell<CDRom>>,
    dma: Rc<RefCell<DMAController>>,
    spu: Rc<RefCell<Spu>>,
    mdec: Rc<RefCell<MDec>>,
    audio_device: Option<Box<dyn AudioDevice>>,
    just_entered_in_step_mode: bool,
    last_cycles: usize,
    run_mode: RunMode,
    logger: Logger,
    gui_event_rx: Receiver<GUIEvent>,
    new_frame: bool,
    warp_mode_enabled: bool,
    audio_muted:bool,
    paused: bool,
    debug_vram_mode: bool,
    dma_in_progress:bool,
    perf: Perf,
    last_cd_op: CDOperation,
    config:Config,
    cheats: Cheats,
    cheats_on: bool,
    shutting_down: bool,
    mouse_accumulator: Arc<MouseAccumulator>,
    mouse_enabled: bool,
    snapshot_manager: SnapshotManager,
    snapshot_request_pending: bool,
    irq_handler: IrqHandler,
}

#[derive(Serialize, Deserialize)]
pub struct EmulatorState {
    emu_version: String,
    timestamp: u64,
    cpu_state: CpuState,
    bus_state: BusState,
    irq_handler_state: IrqHandlerState,
    dma_in_progress: bool,
    disc_state: Option<DiscState>,
}

impl SnapshotAware for Emulator {
    type State = EmulatorState;

    fn snapshot(&self) -> EmulatorState {
        let disc_state = self.cdrom.borrow().get_disc().map(|disc| disc.snapshot());
        EmulatorState {
            emu_version: self.config.emu_version.clone(),
            timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64,
            cpu_state: self.cpu.snapshot(),
            bus_state: self.bus.snapshot(),
            irq_handler_state: self.irq_handler.snapshot(),
            dma_in_progress: self.dma_in_progress,
            disc_state,
        }
    }

    fn restore(&mut self, state: EmulatorState) {
        let dt = chrono::DateTime::from_timestamp_millis( state.timestamp as i64).unwrap();
        info!("Restoring emulator state from {} with version {}", dt.format("%d/%m/%Y %H:%M:%S"), state.emu_version);
        match state.disc_state.as_ref() {
            Some(disc_state) => {
                let disc_path = PathBuf::from(disc_state.original_cue_file_name.clone());
                if !disc_path.exists() {
                    warn!("Disc path '{}' from snapshot does not exist, skipping snapshot", disc_path.to_string_lossy());
                    self.gpu.borrow_mut().get_renderer_mut().message(format!("Disc path '{}' from snapshot does not exist, skipping snapshot", disc_path.to_string_lossy()).as_str(), 4, true);
                    return;
                }
            }
            None => {}
        }
        // restoring state
        self.irq_handler.restore(state.irq_handler_state);
        self.dma_in_progress = state.dma_in_progress;
        self.cpu.restore(state.cpu_state);
        self.bus.restore(state.bus_state);
        self.perf.reset();

        self.gpu.borrow_mut().get_renderer_mut().message(format!("Restored snapshot from slot {} - {} {}",self.snapshot_manager.get_slot(),state.emu_version,dt.format("%d/%m/%Y %H:%M:%S")).as_str(), 4, false);

        match state.disc_state {
            Some(disc_state) => {
                let disc_path = PathBuf::from(disc_state.original_cue_file_name.clone());
                if disc_path.exists() {
                    info!("Loading disc {} from snapshot ...", disc_path.to_string_lossy());
                    self.load_disc(&disc_path.to_string_lossy().to_string(), true,true);
                    self.cdrom.borrow_mut().restore_disc_state_from_snapshot(disc_state);
                }
            }
            None => {}
        }
    }
}

impl Resettable for Emulator {
    fn reset_component(&mut self, hard_reset: bool) {
        self.bus.reset_component(hard_reset);
        self.cpu.reset_component(hard_reset);
        self.just_entered_in_step_mode = false;
        self.run_mode = RunMode::FreeMode;
        self.new_frame = false;
        self.dma_in_progress = false;
        self.perf.initialized = false;
        self.last_cd_op = CDOperation::Idle;

        // send first hblank event
        self.gpu.borrow_mut().send_first_hblank_event(self.bus.get_clock_mut());
        // schedule first audio event
        self.bus.get_clock_mut().schedule_audio_sample();

        info!("Emulator reset done");
    }
}

impl Emulator {
    pub fn new(mut config:Config,logger: Logger,renderer:Box<dyn Renderer>,gui_event_rx: Receiver<GUIEvent>) -> Self {
        info!("Loading bios ...");

        let bios = ArrayMemory::load_from_file(config.bios_path.as_deref().unwrap(),BIOS_LEN,true,0,0).unwrap();
        match PS1_BIOS_SET.get(bios.md5.to_lowercase().as_str()) {
            Some(bios_info) => {
                info!("Bios MD5 found. Name: {} region: {:?} release-date: {}",bios_info.redump_name,bios_info.region,bios_info.date);
            }
            None => {
                warn!("Bios MD5 '{}' not found",bios.md5.to_lowercase());
                if Bios::is_openbios(config.bios_path.clone().unwrap()).is_ok() {
                    info!("OpenBIOS detected");
                    config.open_bios_detected = true;
                }
            }
        }
        info!("Bios MD5: {}",bios.md5);

        info!("Building emulator ...");
        let cpu = Cpu::new(&config);

        let mouse_acc = renderer.get_mouse_accumulator();

        let mdec = Rc::new(RefCell::new(MDec::new()));
        let gpu = Rc::new(RefCell::new(GPU::new(&config,renderer)));
        let cdrom = Rc::new(RefCell::new(CDRom::new(&config)));
        let spu = Rc::new(RefCell::new(Spu::new(AdpcmInterpolation::default())));

        let dma = Rc::new(RefCell::new(DMAController::new()));
        let bus = Bus::new(ClockConfig::NTSC,&config,bios,&dma,&gpu,&cdrom,&mdec,&spu);
        let emu_home = config.emu_home.as_ref().unwrap().clone().join("snapshot");

        let mut emu = Self {
            cpu,bus,
            gpu,
            cdrom,
            dma,
            spu,
            mdec,
            audio_device: None,
            just_entered_in_step_mode: false,
            last_cycles: 0,
            run_mode: RunMode::FreeMode,
            logger,
            gui_event_rx,
            new_frame: false,
            warp_mode_enabled: false,
            audio_muted: false,
            paused: false,
            debug_vram_mode: false,
            dma_in_progress: false,
            perf: Perf::new(Duration::from_millis(4000)),
            last_cd_op: CDOperation::Idle,
            config,
            cheats: Cheats::new(),
            cheats_on: false,
            shutting_down: false,
            mouse_accumulator: mouse_acc,
            mouse_enabled: false,
            snapshot_manager: SnapshotManager::new(emu_home),
            snapshot_request_pending: false,
            irq_handler: IrqHandler::new(),
        };

        // mouse
        emu.mouse_enabled = matches!(emu.config.controllers.controller_1.controller_type,ControllerType::Mouse) || matches!(emu.config.controllers.controller_2.controller_type,ControllerType::Mouse);

        // cheats
        if emu.config.cheats_config.cheats_enabled {
            info!("Cheats enabled:");
            let cheats = Cheats::parse(&emu.config.cheats_config.cheats_codes);
            for cheat in cheats.cheats.iter() {
                info!("{:?}",cheat);
            }
            
            emu.cheats = cheats;
        }

        emu
    }

    fn load_exe(&self,file_name:&str) -> Result<Vec<u8>,String> {
        match fs::read(file_name) {
            Ok(exe) => {
                let magic = &exe[0..8];
                if magic != b"PS-X EXE" {
                    return Err("Invalid magic number".to_string());
                }
                Ok(exe)
            }
            Err(e) => {
                Err(format!("{:?}",e))
            }
        }
    }

    fn load_disc(&mut self,disc_path:&String,allow_exe:bool,is_from_snapshot:bool) {
        // check if the disc path exists
        if !Path::new(&disc_path).exists() {
            error!("Disc path '{}' does not exist",disc_path);
            return;
        }
        let load_exe_pending = allow_exe && disc_path.to_uppercase().ends_with("EXE");

        if load_exe_pending {
            let exe_path = disc_path.as_str();

            info!("Loading exe '{}', waiting CPU to reach loading point ...",exe_path);

            while self.cpu.get_pc() != 0x80030000 {
                self.cpu.execute_next_instruction(&mut self.bus,false);
            }

            match self.load_exe(exe_path) {
                Ok(exe) => {
                    info!("Loading EXE file {} ...",exe_path);
                    self.bus.load_exe(exe,&mut self.cpu);
                }
                Err(error) => {
                    error!("Error while loading EXE file {} : {}",exe_path,error);
                }
            }
        }
        else {
            info!("Loading disc '{}' ...",disc_path);
            if crate::core::cdrom::disc::ArchiveType::from_path(disc_path).is_some() {
                let path = PathBuf::from(disc_path).file_name().unwrap_or_default().to_string_lossy().to_string();
                self.gpu.borrow_mut().get_renderer_mut().set_last_cd_access(CDOperation::DiscUnzippingStart(path));
            }
            match crate::core::cdrom::disc::Disc::new(&disc_path) {
                Ok(disc) => {
                    let region = match self.config.region_policy {
                        RegionPolicyConfig::Auto => {
                            if disc.get_region().is_none() {
                                warn!("Cannot found region on disc {}, default to USA",disc.get_cue_file_name());
                            }
                            disc.get_region().unwrap_or(Region::USA)
                        },
                        RegionPolicyConfig::Usa => Region::USA,
                        RegionPolicyConfig::Japan => Region::Japan,
                        RegionPolicyConfig::Europe => Region::Europe,
                    };

                    let (clock_config,video_mode) = match region {
                        Region::USA | Region::Japan => (ClockConfig::NTSC,VideoMode::Ntsc),
                        Region::Europe => (ClockConfig::PAL,VideoMode::Pal),
                    };
                    info!("Setting region to {:?} and clock to {:?}",region,clock_config);
                    self.bus.get_clock_mut().set_clock_config(clock_config);
                    self.gpu.borrow_mut().get_renderer_mut().set_region(region);
                    self.gpu.borrow_mut().set_video_mode(video_mode);

                    let real_disc_name = disc.get_cue_file_name().clone();
                    if !is_from_snapshot {
                        self.cdrom.borrow_mut().insert_disk(disc);
                    }
                    else {
                        self.cdrom.borrow_mut().restore_disc_from_snapshot(disc);
                    }
                    let disc_name = PathBuf::from(real_disc_name);
                    let name = Path::new(&disc_name)
                        .file_stem()
                        .unwrap()
                        .to_string_lossy()
                        .to_string();
                    let re = Regex::new(r"\([^)]*\)").unwrap();
                    let name_without_parenthesis = re.replace_all(&name, "").to_string();
                    self.gpu.borrow_mut().get_renderer_mut().set_last_cd_access(CDOperation::DiscLoading(name_without_parenthesis));
                }
                Err(e) => {
                    error!("Error while loading disc: {:?}",e);
                    self.gpu.borrow_mut().get_renderer_mut().set_last_cd_access(CDOperation::DiscUnzippingStop);
                }
            }
        }
    }

    pub fn emulate(&mut self) {
        self.cpu.set_bios_tty_capture_enabled(self.config.tty_enabled);

        // send first hblank event
        self.gpu.borrow_mut().send_first_hblank_event(self.bus.get_clock_mut());

        let (loop_tx_cmd, debugger_rx_cmd) = mpsc::channel::<DebuggerResponse>();
        let (debugger_tx_cmd, loop_rx_cmd) = mpsc::channel::<DebuggerCommand>();

        if self.config.debugger_enabled {
            let mut debugger = debugger::Debugger::new(debugger_rx_cmd, debugger_tx_cmd);
            info!("Launching debugger ..");
            spawn(move || debugger.execute() );
        }

        // controllers & memory cards
        self.bus.get_sio0_mut().get_controller_mut(0).set_connected(self.config.controllers.controller_1.controller_enabled);
        self.bus.get_sio0_mut().get_controller_mut(1).set_connected(self.config.controllers.controller_2.controller_enabled);
        if let Some(card_path) = self.config.controllers.controller_1.memory_card_path.as_deref() {
            self.bus.get_sio0_mut().get_controller_mut(0).get_memory_card_mut().set_file_name(String::from(card_path)).unwrap_or_else(|e| error!("Cannot read memory card '{card_path}' for controller 1: {:?}",e));
        }
        if let Some(card_path) = self.config.controllers.controller_2.memory_card_path.as_deref() {
            self.bus.get_sio0_mut().get_controller_mut(1).get_memory_card_mut().set_file_name(String::from(card_path)).unwrap_or_else(|e| error!("Cannot read memory card '{card_path}' for controller 2: {:?}",e));
        }

        // before starting of main loop, sleep a while to let the splash screen to be visible
        while let Ok(event) = self.gui_event_rx.recv() && !matches!(event,GUIEvent::Ready) {}
            
        thread::sleep(Duration::from_millis(2000));
        self.gpu.borrow_mut().get_renderer_mut().set_splash_screen();

        self.just_entered_in_step_mode = false;
        self.run_mode = RunMode::FreeMode;

        // starting audio device
        let mut audio_cpal = CpalAudioDevice::new(self.config.audio_config.buffer_capacity_in_millis);
        if let Ok(()) = audio_cpal.start() {
            self.audio_device = Some(Box::new(audio_cpal));
        }
        // schedule first audio event
        self.bus.get_clock_mut().schedule_audio_sample();

        let debugger_enabled = self.config.debugger_enabled;

        // load disc or snapshot
        if let Some(disc_path) = self.config.disc_path.clone() {
            self.load_disc(&disc_path,true,false);
        }
        else if let Some(slot) = self.config.load_slot && slot < 10 {
            self.snapshot_manager.set_slot(slot as u8);
            self.load_snapshot();
        }

        'main_loop: while !self.shutting_down {
            if self.just_entered_in_step_mode {
                self.send_cpu_info(&loop_tx_cmd);
                self.just_entered_in_step_mode = false;
            }

            while !self.bus.get_clock().has_ready_event() {
                let (send_step,skip_execution) = if debugger_enabled { self.debug(&loop_rx_cmd,&loop_tx_cmd) } else { (false,false) };

                if skip_execution {
                    continue 'main_loop;
                }
                if self.paused {
                    if send_step {
                        self.send_cpu_info(&loop_tx_cmd);
                    }
                    else {
                        self.check_input();
                        thread::sleep(Duration::from_millis(100));
                    }
                    continue 'main_loop;
                }

                // snapshot handling in sync with GPU
                if self.snapshot_request_pending && self.gpu.borrow().is_waiting_command() {
                    self.snapshot_request_pending = false;
                    self.save_snapshot();
                }

                self.last_cycles = self.cpu.execute_next_instruction(&mut self.bus,self.dma_in_progress);

                // DMA
                self.dma_in_progress = self.step_dma();

                // IRQs
                self.irq_handler.forward_to_controller(&mut self.bus);

                if send_step {
                    self.send_cpu_info(&loop_tx_cmd);
                }

                self.bus.get_clock_mut().advance_time(self.last_cycles as u64);
            }

            let events_to_process = self.bus.get_clock_mut().next_events();
            for event in events_to_process {
                self.process_event(event);
            }
            self.irq_handler.forward_to_controller(&mut self.bus);
        }
    }

    /// Runs the DMA for the cycles consumed by the last CPU instruction.
    /// The devices are borrowed only here, for the duration of the transfer, and handed to the DMA as disjoint `&mut`
    /// inside a `DmaCtx`: the DMA controller doesn't hold any reference to them.
    #[inline(always)]
    fn step_dma(&mut self) -> bool {
        let mut dma = self.dma.borrow_mut();
        if let Some(dma_in_progress) = dma.consume_pending_cycles(self.last_cycles) {
            return dma_in_progress;
        }
        let mut gpu = self.gpu.borrow_mut();
        let mut cdrom = self.cdrom.borrow_mut();
        let mut spu = self.spu.borrow_mut();
        let mut mdec = self.mdec.borrow_mut();
        let mut ctx = DmaCtx {
            bus: &mut self.bus,
            gpu: &mut gpu,
            cdrom: &mut cdrom,
            spu: &mut spu,
            mdec: &mut mdec,
        };
        dma.do_dma_for_cpu_cycles(self.last_cycles, &mut ctx, &mut self.irq_handler)
    }

    fn process_event(&mut self,event: Event) {
        match event.event_type {
            EventType::HBlankEnd => {
                self.gpu.borrow_mut().on_hblank_end(event.over_cycles,&mut self.bus);
            }
            EventType::HBlankStart => {
                self.gpu.borrow_mut().on_hblank_start(&mut self.bus,&mut self.irq_handler,event.over_cycles);
            }
            EventType::RasterLineEnd => {
                self.new_frame = self.gpu.borrow_mut().on_raster_line_end(&mut self.bus, &mut self.irq_handler, event.over_cycles);

                if self.new_frame {
                    self.check_input();
                    self.gpu.borrow_mut().get_renderer_mut().set_last_cd_access(self.last_cd_op.clone());
                    // cheats
                    if self.config.cheats_config.cheats_enabled && self.cheats_on {
                        self.cheats.apply(&mut self.bus);
                    }
                    // mouse
                    if self.mouse_enabled {
                        let (dx, dy, is_left_pressed, is_right_pressed) = self.mouse_accumulator.consume();
                        if let Some(mouse) = self.bus.get_sio0_mut().get_mouse_controller_mut() {
                            mouse.on_mouse_event(MouseInfo::DXYMotion(dx.clamp(-128, 127) as i8, dy.clamp(-128, 127) as i8));
                        }
                        if let Some(mouse) = self.bus.get_sio0_mut().get_mouse_controller_mut() {
                            mouse.on_mouse_event(MouseInfo::LeftButton(is_left_pressed));
                            mouse.on_mouse_event(MouseInfo::RightButton(is_right_pressed));
                        }
                    }
                }
            }
            EventType::Timer0 => {
                let (timer0,clock) = self.bus.get_timer0_and_clock_mut();
                timer0.on_timer_expired(clock,&mut self.irq_handler);
            }
            EventType::Timer1 => {
                let (timer1,clock) = self.bus.get_timer1_and_clock_mut();
                timer1.on_timer_expired(clock,&mut self.irq_handler);
            }
            EventType::Timer2 => {
                let (timer2,clock) = self.bus.get_timer2_and_clock_mut();
                timer2.on_timer_expired(clock,&mut self.irq_handler);
            }
            e@(EventType::SIO0Byte | EventType::SIO0Ack) => {
                let (sio0,clock) = self.bus.get_sio0_and_clock_mut();
                sio0.on_event(e,clock,&mut self.irq_handler);
            }
            EventType::GPUCommandCompleted => {
                self.gpu.borrow_mut().command_completed(self.bus.get_clock_mut(), &mut self.irq_handler);
            }
            EventType::Audio44100 => {
                let mut cdrom = self.cdrom.borrow_mut();
                self.last_cd_op = cdrom.clock_44100hz(&mut self.irq_handler);
                let sample = AudioSample::new_lr(self.spu.borrow_mut().clock(&cdrom,&mut self.irq_handler));
                if let Some(audio_device) = self.audio_device.as_mut() {
                    if !self.warp_mode_enabled && !self.audio_muted {
                        audio_device.play_sample(sample);
                    }
                    // reschedule event
                    self.bus.get_clock_mut().schedule_audio_sample();
                }
                let clock = self.bus.get_clock();
                let perf = self.perf.throttle(clock.current_time(),clock.get_clock_config(),self.warp_mode_enabled);
                self.gpu.borrow_mut().set_last_cpu_perf(perf);
            }
        }
    }

    fn check_input(&mut self) {
        if let Ok(event) = self.gui_event_rx.try_recv() {
            match event {
                GUIEvent::Controller(controller_id, button, pressed) => {
                    //println!("Button {:?} pressed: {}",button,pressed);
                    self.bus.get_sio0_mut().get_controller_mut(controller_id).on_controller_event(button, pressed);
                }
                GUIEvent::WarpMode => {
                    self.warp_mode_enabled ^= true;
                    self.gpu.borrow_mut().get_renderer_mut().set_warp_mode(self.warp_mode_enabled);
                    info!("Throttling enabled: {}",!self.warp_mode_enabled);
                }
                GUIEvent::Mute => {
                    self.audio_muted ^= true;
                    self.gpu.borrow_mut().get_renderer_mut().set_audio_mute(self.audio_muted);
                }
                GUIEvent::Paused => {
                    self.paused ^= true;
                    self.gpu.borrow_mut().get_renderer_mut().set_paused(self.paused);
                }
                GUIEvent::VRAMDebugMode => {
                    self.debug_vram_mode ^= true;
                    self.gpu.borrow_mut().set_show_vram(self.debug_vram_mode);
                }
                GUIEvent::Shutdown => {
                    self.shutdown();
                    self.gpu.borrow_mut().get_renderer_mut().shutdown();
                    self.shutting_down = true;
                }
                GUIEvent::InsertDisc(disc_path) => {
                    self.load_disc(&disc_path.to_string_lossy().to_string(),false,false);
                }
                GUIEvent::Cheat => {
                    self.cheats_on ^= true;
                    info!("Cheating is {}",self.cheats_on);
                }
                GUIEvent::Reset(hard_reset) => {
                    self.reset_component(hard_reset);
                }
                GUIEvent::Ready => {}
                GUIEvent::SnapshotSlotSelect(slot) => {
                    self.snapshot_manager.set_slot(slot);
                }
                GUIEvent::SnapshotSaveRequest => {
                    self.snapshot_request_pending = true;
                }
                GUIEvent::SnapshotLoadRequest => {
                    self.load_snapshot();
                }
            }
        }
    }
    
    fn shutdown(&mut self) {
        info!("Shutting down ...");
        
        self.bus.get_sio0_mut().get_controller_mut(0).save();
        self.bus.get_sio0_mut().get_controller_mut(1).save();
    }

    #[inline(always)]
    fn debug(&mut self,loop_rx_cmd:&Receiver<DebuggerCommand>,loop_tx_cmd:&Sender<DebuggerResponse>) -> (bool,bool) {
        match self.run_mode {
            RunMode::StepByStepMode => {
                self.handle_step_by_step_mode(&loop_rx_cmd,&loop_tx_cmd)
            },
            RunMode::BreakMode(ref breaks) => {
                if self.handle_break_mode(&breaks,&loop_tx_cmd) {
                    self.run_mode = RunMode::StepByStepMode;
                    self.just_entered_in_step_mode = true;
                    (false,true)
                }
                else {
                    (false,false)
                }
            },
            RunMode::FreeMode => {
                if self.new_frame || self.paused {
                    while let Ok(cmd) = loop_rx_cmd.try_recv() {
                        match cmd {
                            DebuggerCommand::RunModeChanged(mode) => {
                                self.run_mode = mode;
                                if self.run_mode == RunMode::StepByStepMode {
                                    self.just_entered_in_step_mode = true;
                                    return (true, false)
                                }
                            },
                            DebuggerCommand::Step => {
                                self.just_entered_in_step_mode = true;
                                self.run_mode = RunMode::StepByStepMode;
                                return (true, true)
                            }
                            _ => {
                                todo!("Unimplemented command {:?}", cmd);
                            }
                        }
                    }
                    (false,false)
                }
                else {
                    (false,false)
                }
            }
        }
    }

    fn handle_break_mode(&self,breaks:&BreakPoints,loop_tx_cmd:&Sender<DebuggerResponse>) -> bool {
        let pc = self.cpu.get_pc();
        if let Some(opcode) = breaks.opcode && self.cpu.get_last_opcode() == opcode {
            info!("Break on opcode {:08X} at {:08X}",opcode,pc - 4);
            loop_tx_cmd.send(DebuggerResponse::BreakAt(pc)).unwrap();
            true
        }
        else if breaks.execute.contains(&pc) {
            info!("Break on execute at {:08X}",pc);
            loop_tx_cmd.send(DebuggerResponse::BreakAt(pc)).unwrap();
            true
        }
        else if let Some(break_read_addr) = self.cpu.get_last_mem_read_address() && breaks.read.contains(&break_read_addr) {
            info!("Break on read at {:08X}. Read value {:08X}",break_read_addr,self.cpu.get_last_mem_rw_value());
            loop_tx_cmd.send(DebuggerResponse::BreakAt(break_read_addr)).unwrap();
            true
        }
        else if let Some(break_write_addr) = self.cpu.get_last_mem_write_address() && breaks.write.contains(&break_write_addr) {
            info!("Break on write at {:08X}. Written value {:08X}",break_write_addr,self.cpu.get_last_mem_rw_value());
            loop_tx_cmd.send(DebuggerResponse::BreakAt(break_write_addr)).unwrap();
            true
        }
        else {
            false
        }
    }

    fn handle_step_by_step_mode(&mut self,loop_rx_cmd:&Receiver<DebuggerCommand>,loop_tx_cmd:&Sender<DebuggerResponse>) -> (bool,bool) {
        match loop_rx_cmd.recv().unwrap() {
            DebuggerCommand::Log(level) => {
                self.logger.set_log_level(level.as_str());
                (false,true)
            },
            DebuggerCommand::Step => {
                // ok, step
                (true,false)
            },
            DebuggerCommand::ReqCpuRegs => {
                match self.get_step_info() {
                    Some(info) => {
                        loop_tx_cmd.send(info).unwrap();
                    },
                    None => {}
                }
                (false,true)
            },
            DebuggerCommand::ReqCop0Regs => {
                let regs = self.bus.get_cop0().get_regs().clone();
                loop_tx_cmd.send(DebuggerResponse::Cop0Regs(debugger::Cop0Registers { regs })).unwrap();
                (false,true)
            },
            DebuggerCommand::RunModeChanged(mode) => {
                self.run_mode = mode;
                (false,false)
            },
            DebuggerCommand::ReadMemory(address, length, size) => {
                let step = (size >> 3) as u32;
                let base_address = address;
                let mut address = address;
                let mut buffer = Vec::with_capacity(length);
                for _ in 0..length {
                    let e = match size {
                        8 => self.bus.peek::<8>(address),
                        16 => self.bus.peek::<16>(address),
                        32 => self.bus.peek::<32>(address),
                        _ => None
                    };
                    buffer.push(e.or_else(|| Some(0xFFFFFFFFu32)).unwrap());
                    address += step;
                };
                loop_tx_cmd.send(debugger::DebuggerResponse::Memory(base_address, buffer)).unwrap();
                (false,true)
            },
        }
    }

    fn send_cpu_info(&mut self,loop_tx_cmd: &Sender<DebuggerResponse>) {
        // send initial info
        match self.get_step_info() {
            Some(info) => {
                loop_tx_cmd.send(info).unwrap();
            },
            None => {}
        }
    }

    fn get_step_info(&mut self) -> Option<DebuggerResponse> {
        let pc = self.cpu.get_pc();
        match self.bus.read::<32>(pc,false) {
            ReadMemoryAccess::Read(instruction,_) => {
                let dis = disassembler::disassemble(pc,instruction);
                let regs = self.cpu.get_registers().clone();
                let lo = self.cpu.get_lo();
                let hi = self.cpu.get_hi();
                Some(DebuggerResponse::CpuRegs(dis,debugger::CpuRegisters {pc,regs,lo,hi,dma_in_progress: self.dma_in_progress},self.last_cycles))
            },
            other => {
                error!("Unexpected fetching error {:?}",other);
                None
            }
        }
    }

    fn save_snapshot(&mut self) {
        self.gpu.borrow_mut().get_renderer_mut().message(format!("Saving snapshot to slot {}",self.snapshot_manager.get_slot()).as_str(), 2, false);
        match self.snapshot_manager.save_state(self) {
            Ok(_) => {},
            Err(e) => {
                error!("Failed to save snapshot: {}", e);
                self.gpu.borrow_mut().get_renderer_mut().message(format!("Error while saving snapshot to slot {}",self.snapshot_manager.get_slot()).as_str(), 4, true);
            }
        }
    }

    fn load_snapshot(&mut self) {
        self.gpu.borrow_mut().get_renderer_mut().message(format!("Loading snapshot from slot {}",self.snapshot_manager.get_slot()).as_str(), 1, false);
        match self.snapshot_manager.load_state::<EmulatorState>() {
            Ok(state) => {
                self.restore(state);
            }
            Err(e) => {
                error!("Failed to load snapshot: {}", e);
                self.gpu.borrow_mut().get_renderer_mut().message(format!("Error while loading snapshot from slot {}",self.snapshot_manager.get_slot()).as_str(), 4, true);
            }
        }
    }
}