use crate::core::Resettable;
use crate::core::cdrom::CDRom;
use crate::core::clock::Clock;
use crate::core::gpu::GPU;
use crate::core::interrupt::{InterruptType, IrqHandler};
use crate::core::mdec::MDec;
use crate::core::memory::bus::Bus;
use crate::core::memory::{Memory, ReadMemoryAccess, WriteMemoryAccess};
use crate::core::snapshot::SnapshotAware;
use crate::core::spu::Spu;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DMAChannelState {
    id: usize,
    madr: u32,
    madr_read: u32,
    bcr: u32,
    chcr: u32,
    enabled: bool,
    bus_error: bool,
    sync_mode: SyncMode,
    transfer_direction: TransferDirection,
    remaining_words: u32,
    remaining_blocks: u32,
    waiting_next_block: bool,
    chopping_window_words: usize,
    chopping_window_cycles: usize,
    linked_list_header: Option<(u32, u32)>,
    header_in_a_row_count: usize,
    cycles_per_word: usize,
    // `started` is not saved, to keep the snapshot format compatible: it's derived from chcr on restore
}

pub trait DmaDevice {
    // tells how many cpu cycles are needed to transfer one word
    const DMA_CYCLES_PER_WORD: usize = 1;
    // true if device is ready for DMA transfer
    fn is_dma_ready(&self) -> bool;
    // true if device requests a word now
    fn dma_request(&self) -> bool;
    // RAM -> device
    fn dma_write(&mut self, word: u32,clock:&mut Clock,irq_handler:&mut IrqHandler);
    // device -> RAM
    fn dma_read(&mut self) -> u32;
}

/// Device attached to a DMA channel.
/// The channel stores only this identifier: the actual device is supplied at transfer time through [`DmaCtx`],
/// so no shared ownership (`Rc<RefCell<..>>`) is needed between the DMA controller and the devices.
#[derive(Debug,Copy,Clone,PartialEq,Eq)]
enum DmaPort {
    MDecIn,
    MDecOut,
    Gpu,
    CdRom,
    Spu,
    Pio,
    Otc,
}

impl DmaPort {
    const CHANNELS: [DmaPort; 7] = [DmaPort::MDecIn, DmaPort::MDecOut, DmaPort::Gpu, DmaPort::CdRom, DmaPort::Spu, DmaPort::Pio, DmaPort::Otc];

    #[inline(always)]
    fn from_channel(channel: usize) -> Self {
        Self::CHANNELS[channel]
    }

    fn cycles_per_word(self) -> usize {
        match self {
            DmaPort::Gpu => <GPU as DmaDevice>::DMA_CYCLES_PER_WORD,
            DmaPort::CdRom => <CDRom as DmaDevice>::DMA_CYCLES_PER_WORD,
            DmaPort::Spu => <Spu as DmaDevice>::DMA_CYCLES_PER_WORD,
            DmaPort::MDecIn | DmaPort::MDecOut | DmaPort::Pio | DmaPort::Otc => 1,
        }
    }
}

/// Everything a DMA transfer needs, borrowed for the duration of the transfer only.
/// Each field is a distinct `&mut`, so aliasing between the controller and the devices is checked at compile time.
pub struct DmaCtx<'a> {
    pub bus: &'a mut Bus,
    pub gpu: &'a mut GPU,
    pub cdrom: &'a mut CDRom,
    pub spu: &'a mut Spu,
    pub mdec: &'a mut MDec,
}

impl DmaCtx<'_> {
    #[inline(always)]
    fn is_dma_ready(&self, port: DmaPort) -> bool {
        match port {
            DmaPort::MDecIn => true,
            DmaPort::MDecOut => self.mdec.data_out_request(),
            DmaPort::Gpu => self.gpu.is_dma_ready(),
            DmaPort::CdRom => self.cdrom.is_dma_ready(),
            DmaPort::Spu => self.spu.is_dma_ready(),
            DmaPort::Pio | DmaPort::Otc => true,
        }
    }

    #[inline(always)]
    fn dma_request(&self, port: DmaPort) -> bool {
        match port {
            DmaPort::MDecIn => true,
            DmaPort::MDecOut => self.mdec.data_out_request(),
            DmaPort::Gpu => self.gpu.dma_request(),
            DmaPort::CdRom => self.cdrom.dma_request(),
            DmaPort::Spu => self.spu.dma_request(),
            DmaPort::Pio | DmaPort::Otc => true,
        }
    }

    #[inline(always)]
    fn dma_write(&mut self, port: DmaPort, word: u32, irq_handler: &mut IrqHandler) {
        match port {
            DmaPort::MDecIn => self.mdec.write_command(word),
            DmaPort::MDecOut => {}
            DmaPort::Gpu => self.gpu.dma_write(word, self.bus.get_clock_mut(), irq_handler),
            DmaPort::CdRom => self.cdrom.dma_write(word, self.bus.get_clock_mut(), irq_handler),
            DmaPort::Spu => self.spu.dma_write(word, self.bus.get_clock_mut(), irq_handler),
            DmaPort::Pio | DmaPort::Otc => {}
        }
    }

    #[inline(always)]
    fn dma_read(&mut self, port: DmaPort) -> u32 {
        match port {
            DmaPort::MDecIn => 0,
            DmaPort::MDecOut => self.mdec.read_data(),
            DmaPort::Gpu => self.gpu.dma_read(),
            DmaPort::CdRom => self.cdrom.dma_read(),
            DmaPort::Spu => self.spu.dma_read(),
            DmaPort::Pio | DmaPort::Otc => 0,
        }
    }
}

#[derive(Debug,Copy,Clone,Serialize,Deserialize)]
enum SyncMode {
    Manual,
    Slice,
    LinkedList,
    Reserved,
}

impl SyncMode {
    fn from_chcr(chcr:u32) -> Self {
        match (chcr >> 9) & 3 {
            // Transfer starts when the CPU writes to the Trigger bit and transfers everything at once
            0 => SyncMode::Manual,
            // Sync blocks to DMA requests
            1 => SyncMode::Slice,
            // Used to transfer GPU command lists
            2 => SyncMode::LinkedList,
            // Reserved
            3 => SyncMode::Reserved,
            _ => unreachable!()
        }
    }
}
#[derive(Debug,PartialEq,Copy,Clone,Serialize,Deserialize)]
enum TransferDirection {
    DeviceToRAM,
    RAMToDevice,
}

impl TransferDirection {
    fn from_chcr(chcr: u32) -> Self {
        match chcr & 1 {
            0 => TransferDirection::DeviceToRAM,
            1 => TransferDirection::RAMToDevice,
            _ => unreachable!()
        }
    }
}
#[derive(Debug,Serialize,Deserialize)]
enum DMAResult {
    InProgress,
    LeaveBus,
    Finished,
    BlockFinished(bool,usize), // true = last block finished
}
#[derive(Debug,Serialize,Deserialize)]
enum IrqDMAType {
    EntireTransferComplete,
    BlockComplete,
}

/*
bcr:
    For SyncMode=0 (ie. for OTC and CDROM):
      0-15  BC    Number of words (0001h..FFFFh) (or 0=10000h words)
      16-31 0     Not used (usually 0 for OTC, or 1 ("one block") for CDROM)
    For SyncMode=1 (ie. for MDEC, SPU, and GPU-vram-data):
      0-15  BS    Blocksize (words) ;for GPU/SPU max 10h, for MDEC max 20h
      16-31 BA    Amount of blocks  ;ie. total length = BS*BA words
    For SyncMode=2 (ie. for GPU-command-lists):
      0-31  0     Not used (should be zero) (transfer ends at END-CODE in list)

    BC/BS/BA can be in range 0001h..FFFFh (or 0=10000h). For BS, take care not to set the blocksize larger than the buffer of the corresponding unit can hold. (GPU and SPU both have a 16-word buffer). A larger blocksize means faster transfer.
    SyncMode=1 decrements BA to zero, SyncMode=0 with chopping enabled decrements BC to zero (aside from that two cases, D#_BCR isn't changed during/after transfer).
chcr:
  0     Transfer direction (0=device to RAM, 1=RAM to device)
  1     MADR increment per step (0=+4, 1=-4)
  2-7   Unused
  8     When 1:
        -Burst mode: enable "chopping" (cycle stealing by CPU)
        -Slice mode: Causes DMA to hang
        -Linked-list mode: Transfer header before data?
  9-10  Transfer mode (SyncMode)
        0=Burst (transfer data all at once after DREQ is first asserted)
        1=Slice (split data into blocks, transfer next block whenever DREQ is asserted)
        2=Linked-list mode
        3=Reserved
  11-15 Unused
  16-18 Chopping DMA window size (1 << N words)
  19    Unused
  20-22 Chopping CPU window size (1 << N cycles)
  23    Unused
  24    Start transfer (0=stopped/completed, 1=start/busy)
  25-27 Unused
  28    Force transfer start without waiting for DREQ
  29    In forced-burst mode, pauses transfer while set.
        In other modes, stops bit 28 from being cleared after a slice is transferred.
        No effect when transfer was caused by a DREQ.
  30    Perform bus snooping (allows DMA to read from -nonexistent- cache?)
  31    Unused

  Bit 28 is automatically cleared upon BEGIN of the transfer, this bit needs to be set only in SyncMode=0 (setting it in other SyncModes would force the first block to be transferred instantly without DREQ, which isn't desired).
  Bit 24 is automatically cleared upon COMPLETION of the transfer, this bit must be always set for all SyncModes when starting a transfer.
  For DMA6/OTC there are some restrictions, D6_CHCR has only three read/write-able bits: 24,28,30. All other bits are read-only: bit 1 is always 1 (increment=-4), and the other bits are always 0.
 */
struct DMAChannel {
    id: usize,
    // 1F801080h+N*10h - D#_MADR - DMA base address (Channel 0..6) (R/W)
    // 0-23  Memory Address where the DMA will start reading from/writing to
    // 24-31 Not used (always zero)
    madr: u32,
    // In SyncMode=0, the hardware doesn't update the MADR registers
    // In SyncMode=1 and SyncMode=2, the hardware does update MADR (it will contain the start address of the currently transferred block; at transfer end, it'll hold the end-address in SyncMode=1, or the end marker in SyncMode=2)
    madr_read: u32,
    // 1F801084h+N*10h - D#_BCR - DMA Block Control (Channel 0..6) (R/W)
    bcr: u32,
    // 1F801088h+N*10h - D#_CHCR - DMA Channel Control (Channel 0..6) (R/W)
    chcr: u32,
    enabled: bool,
    bus_error: bool,
    port: DmaPort,
    sync_mode: SyncMode,
    transfer_direction: TransferDirection,
    pub remaining_words: u32,
    pub remaining_blocks: u32,
    waiting_next_block: bool,
    chopping_window_words: usize,
    chopping_window_cycles: usize,
    linked_list_header: Option<(u32,u32)>,
    header_in_a_row_count: usize,
    cycles_per_word: usize,
    // true once the transfer has really begun (bit 28 consumed): it lets a Manual transfer be resumed after
    // it has left the bus (chopping, device not ready, preemption) even if the trigger bit is no longer set
    started: bool,
}

impl Resettable for DMAChannel {
    fn reset_component(&mut self, hard_reset: bool) {
        self.madr = 0;
        self.madr_read = 0;
        self.bcr = 0;
        self.chcr = 0;
        self.enabled = false;
        self.bus_error = false;
        self.remaining_words = 0;
        self.remaining_blocks = 0;
        self.waiting_next_block = false;
        self.chopping_window_words = 0;
        self.chopping_window_cycles = 0;
        self.linked_list_header = None;
        self.header_in_a_row_count = 0;
        self.started = false;
        self.sync_mode = SyncMode::Slice;
        self.transfer_direction = TransferDirection::DeviceToRAM;
        info!("DMAChannel#{} reset done",self.id);
    }
}

impl DMAChannel {
    fn new(id:usize) -> DMAChannel {
        let port = DmaPort::from_channel(id);
        DMAChannel {
            id,
            madr: 0,
            madr_read: 0,
            bcr: 0,
            chcr: 0,
            enabled: false,
            bus_error: false,
            port,
            sync_mode: SyncMode::Slice,
            transfer_direction: TransferDirection::DeviceToRAM,
            remaining_words: 0,
            remaining_blocks: 0,
            waiting_next_block: false,
            chopping_window_words: 0,
            chopping_window_cycles: 0,
            linked_list_header: None,
            header_in_a_row_count: 0,
            cycles_per_word: port.cycles_per_word(),
            started: false,
        }
    }

    #[inline(always)]
    fn get_cycles_per_word(&self) -> usize {
        self.cycles_per_word
    }

    fn get_bus_error(&mut self) -> bool {
        let bus_error = self.bus_error;
        self.bus_error = false;
        bus_error
    }

    fn transfer_completed(&mut self) {
        debug!("Transfer of channel #{} completed", self.id);
        // chcr: Bit 24 is automatically cleared upon COMPLETION of the transfer, this bit must be always set for all SyncModes when starting a transfer.
        self.chcr &= !(1 << 24);
        self.linked_list_header = None;
        self.started = false;
    }

    fn do_dma(&mut self,ctx: &mut DmaCtx,irq_handler:&mut IrqHandler) -> DMAResult {
        // chcr: Bit 28 is automatically cleared upon BEGIN of the transfer, this bit needs to be set only in SyncMode=0 (setting it in other SyncModes would force the first block to be transferred instantly without DREQ, which isn't desired).
        if self.chcr & (1 << 28) != 0 {
            self.chcr &= !(1 << 28);
        }
        // from now on the transfer can be resumed without the trigger bit (see is_ready)
        self.started = true;
        match self.sync_mode {
            SyncMode::Manual => {
                // verify if someone stopped the transfer
                if !self.is_active() { // the transfer is not active anymore
                    return DMAResult::Finished;
                }
                if self.id == 6 {
                    if matches!(self.transfer_direction,TransferDirection::DeviceToRAM) {
                        self.do_dma_channel6_ot(ctx.bus)
                    }
                    else {
                        warn!("DMA OT wrong direction (RAM->DEVICE)");
                        DMAResult::Finished
                    }

                }
                else {
                    self.do_dma_manual(ctx,irq_handler)
                }
            }
            SyncMode::Slice => {
                // verify if someone stopped the transfer
                if !self.is_active() { // the transfer is not active anymore
                    return DMAResult::BlockFinished(true,0);
                }
                self.do_dma_slice(ctx,irq_handler)
            },
            SyncMode::LinkedList | SyncMode::Reserved => {
                // verify if someone stopped the transfer
                if !self.is_active() { // the transfer is not active anymore
                    return DMAResult::Finished;
                }
                self.do_dma_linked_list(ctx,irq_handler)
            },
        }
    }

    fn do_dma_channel6_ot(&mut self, bus: &mut Bus) -> DMAResult {
        // chopping is not supported
        if self.remaining_words == 1 {
            bus.write::<32>(self.madr, 0xFF_FFFF);
            debug!("DMA OT last writing: {:08X}",self.madr);
        }
        else {
            let target = self.madr;
            self.madr = if (self.chcr & 2) == 0 { self.madr.wrapping_add(4) } else { self.madr.wrapping_sub(4) };
            self.madr &= 0xFF_FFFC;
            match bus.write::<32>(target, self.madr) {
                WriteMemoryAccess::Write(_) => debug!("DMA OT writing: {:08X} = {:08X} remaining words={:4X}",target,self.madr,self.remaining_words),
                _ => {
                    warn!("DMA Bus error while accessing address {:08X}",target);
                    self.bus_error = true
                }
            }

        }
        self.remaining_words = self.remaining_words.wrapping_sub(1);
        if self.remaining_words == 0 {
            self.transfer_completed();
            DMAResult::Finished
        }
        else {
            DMAResult::InProgress
        }
    }
    fn do_dma_manual(&mut self, ctx: &mut DmaCtx,irq_handler:&mut IrqHandler) -> DMAResult {
        let chopping = (self.chcr & 0x100) != 0;
        if chopping {
            if self.chopping_window_words == 0 {
                self.chopping_window_cycles -= 1;
                if self.chopping_window_cycles == 0 {
                    self.update_chopping_windows();
                }
                else {
                    return DMAResult::LeaveBus
                }
            }
        }
        if !self.dma_read_write_word(ctx,irq_handler) {
            return DMAResult::LeaveBus;
        }
        self.remaining_words = self.remaining_words.wrapping_sub(1);
        if self.remaining_words == 0 {
            self.transfer_completed();
            DMAResult::Finished
        }
        else {
            if chopping {
                self.chopping_window_words -= 1;
                if self.chopping_window_words == 0 {
                    DMAResult::LeaveBus
                }
                else {
                    DMAResult::InProgress
                }
            }
            else {
                DMAResult::InProgress
            }
        }
    }

    #[inline(always)]
    fn dma_read_write_word(&mut self, ctx: &mut DmaCtx,irq_handler:&mut IrqHandler) -> bool  {
        if !ctx.is_dma_ready(self.port) {
            return false;
        }
        let target = self.madr;
        self.madr = if (self.chcr & 2) == 0 { self.madr.wrapping_add(4) } else { self.madr.wrapping_sub(4) };
        self.madr &= 0xFF_FFFC;
        match self.transfer_direction {
            TransferDirection::DeviceToRAM => {
                let device_read = ctx.dma_read(self.port);
                match ctx.bus.write::<32>(target, device_read) {
                    WriteMemoryAccess::Write(_) => {}
                    _ => {
                        warn!("DMA Bus error while accessing address {:08X}",target);
                        self.bus_error = true
                    }
                }
            }
            TransferDirection::RAMToDevice => {
                match ctx.bus.read::<32>(target, false) {
                    ReadMemoryAccess::Read(mem_read,_) => ctx.dma_write(self.port,mem_read,irq_handler),
                    _ => {
                        warn!("DMA Bus error while accessing address {:08X}",target);
                        self.bus_error = true
                    }
                }
            }
        }
        true
    }
    fn do_dma_slice(&mut self, ctx: &mut DmaCtx,irq_handler:&mut IrqHandler) -> DMAResult {
        if self.waiting_next_block {
            // check if device has another block available
            if ctx.dma_request(self.port) {
                self.waiting_next_block = false;
            }
            else {
                // keep waiting...
                return DMAResult::LeaveBus;
            }
        }

        while self.remaining_words > 0 {
            if !self.dma_read_write_word(ctx,irq_handler) {
                return DMAResult::LeaveBus;
            }
            self.remaining_words = self.remaining_words.wrapping_sub(1);
        }

        self.remaining_blocks = self.remaining_blocks.wrapping_sub(1);
        if self.remaining_blocks == 0 {
            self.transfer_completed();
            DMAResult::BlockFinished(true,(self.bcr & 0xFFFF) as usize)
        }
        else {
            self.update_remaining_blocks_words(true);
            self.waiting_next_block = true;
            DMAResult::BlockFinished(false,(self.bcr & 0xFFFF) as usize)
        }
    }
    fn do_dma_linked_list(&mut self, ctx: &mut DmaCtx,irq_handler:&mut IrqHandler) -> DMAResult {
        if !matches!(self.transfer_direction,TransferDirection::RAMToDevice) {
            warn!("DMA linked list set transfer to Device->RAM");
            return DMAResult::Finished;
        }
        if !ctx.is_dma_ready(self.port) {
            return DMAResult::LeaveBus;
        }
        let target = self.madr;
        self.madr = if (self.chcr & 2) == 0 { self.madr.wrapping_add(4) } else { self.madr.wrapping_sub(4) };
        self.madr &= 0xFF_FFFC;

        let word = match ctx.bus.read::<32>(target, false) {
            ReadMemoryAccess::Read(mem_read,_) => mem_read,
            _ => {
                self.bus_error = true;
                warn!("DMA Bus error while accessing address {:08X}",target);
                0
            }
        };

        let (next_node_address,extra_words) = match self.linked_list_header {
            None => {
                self.header_in_a_row_count += 1;
                let next_node_address = word & 0xFFFFFF;
                let words = word >> 24;
                self.linked_list_header = Some((next_node_address, words));
                return DMAResult::InProgress;
            }
            Some(h) => h,
        };

        if extra_words == 0 {
            // The transfer is stopped once an end marker is reached. On some (earlier?) CPU revisions any address with bit 23 set will be interpreted as an end marker,
            // while on other revisions all bits must be set (i.e. the address must be FFFFFF)
            if (next_node_address & 0x800000) != 0 {
                self.madr_read = next_node_address;
                self.transfer_completed();
                return DMAResult::Finished;
            }
            self.madr = next_node_address;
            self.linked_list_header = None;
            // Hack: here we would have returned LeaveBus but...
            // break Sony Logo
            // to pass chain-looping test we have to leave bus to CPU even when no words are transferred
            // the hack counts how many times a header is encountered and if it goes over a threshold (1024) means we are looping...
            if self.header_in_a_row_count < 1024 {
                DMAResult::InProgress
            }
            else {
                DMAResult::LeaveBus
            }
        }
        else {
            self.header_in_a_row_count = 0;
            // send word to device
            ctx.dma_write(self.port,word,irq_handler);
            self.linked_list_header = Some((next_node_address, extra_words - 1));
            DMAResult::LeaveBus
        }
    }

    #[inline(always)]
    fn is_active(&self) -> bool {
        (self.chcr & (1 << 24)) != 0
    }
    /*
    Bit 28 is automatically cleared upon BEGIN of the transfer, this bit needs to be set only in SyncMode=0 (setting it in other SyncModes would force the first block to be transferred instantly without DREQ, which isn't desired).
    Bit 24 is automatically cleared upon COMPLETION of the transfer, this bit must be always set for all SyncModes when starting a transfer.
     */
    #[inline(always)]
    fn is_ready(&self,ctx: &DmaCtx) -> bool {
        self.is_ready_with(ctx.is_dma_ready(self.port),ctx.dma_request(self.port))
    }

    /// Device independent part of [`Self::is_ready`]: `device_ready` and `dreq` are the device's answers.
    #[inline(always)]
    fn is_ready_with(&self,device_ready: bool,dreq: bool) -> bool {
        if !self.enabled || !self.is_active() {
            return false;
        }
        let trigger = (self.chcr & (1 << 28)) != 0;

        match self.sync_mode {
            // a Manual transfer needs the trigger only to begin: once started it can be resumed after leaving the bus
            SyncMode::Manual => (trigger || self.started) && device_ready,
            // between two blocks the channel waits for the device's DREQ
            SyncMode::Slice => {
                if self.waiting_next_block && !dreq {
                    return false;
                }
                device_ready
            }
            SyncMode::LinkedList | SyncMode::Reserved => device_ready,
        }
    }

    fn read_madr(&self) -> u32 {
        self.madr_read
    }
    fn write_madr(&mut self, value: u32) {
        self.madr = value & 0xFF_FFFC;
        self.madr_read = value;
        debug!("Channel[{}] write memory address: {:08X}",self.id,value);
    }
    // SyncMode=1 decrements BA to zero, SyncMode=0 with chopping enabled decrements BC to zero
    // (aside from that two cases, D#_BCR isn't changed during/after transfer).
    fn read_bcr(&self) -> u32 {
        match self.sync_mode {
            SyncMode::Manual => {
                if (self.chcr & 0x100) != 0 {
                    self.remaining_words
                }
                else {
                    self.bcr
                }
            }
            SyncMode::Slice => {
                self.bcr & 0xFFFF | self.remaining_blocks << 16
            }
            SyncMode::LinkedList | SyncMode::Reserved => self.bcr,
        }
    }
    fn write_bcr(&mut self,value:u32) {
        self.bcr = value;
        self.update_remaining_blocks_words(false);
        debug!("Channel[{}] write block control register: {:08X}",self.id,value);
    }
    fn read_chcr(&self) -> u32 {
        self.chcr
    }
    fn write_chcr(&mut self, value:u32) {
        self.chcr = value;
        let chopping = (self.chcr & 0x100) != 0;
        // For DMA6/OTC there are some restrictions, D6_CHCR has only three read/write-able bits: 24,28,30.
        // All other bits are read-only: bit 1 is always 1 (increment=-4), and the other bits are always 0.
        if self.id == 6 {
            self.chcr &= (1 << 24) | (1 << 28) | (1 << 30);
            self.chcr |= 2;
        }

        self.sync_mode = SyncMode::from_chcr(self.chcr);
        self.transfer_direction = TransferDirection::from_chcr(self.chcr);

        self.update_remaining_blocks_words(false);
        self.update_chopping_windows();
        self.waiting_next_block = false;
        self.linked_list_header = None;
        // counters have been reloaded: a Manual transfer must wait for the trigger again
        self.started = false;
        debug!("Channel[{}] write control register: {:08X} direction={:?} syncMode={:?} active={} trigger={} remaining_words={:04X} remaining_blocks={:04X} madr={:08X} chopping={chopping}",self.id,value,self.transfer_direction,self.sync_mode,(value & (1 << 24)) != 0,(value & (1 << 28)) != 0,self.remaining_words,self.remaining_blocks,self.madr);
    }

    fn update_chopping_windows(&mut self) {
        let chopping_words = (self.chcr >> 16) & 7; // 16-18 Chopping DMA window size (1 << N words)
        let chopping_cycles = (self.chcr >> 20) & 7; // 20-22 Chopping CPU window size (1 << N cycles)
        self.chopping_window_words = 1 << chopping_words;
        self.chopping_window_cycles = 1 << chopping_cycles;
        debug!("DMA chopping words={} cycles={}",self.chopping_window_words,self.chopping_window_cycles);
    }

    fn update_remaining_blocks_words(&mut self,only_words:bool) {
        match self.sync_mode {
            SyncMode::Manual => {
                self.remaining_words = self.bcr & 0xFFFF;
                if self.remaining_words == 0 {
                    self.remaining_words = 0x10000;
                }
                self.remaining_blocks = 0;
            }
            SyncMode::Slice => {
                self.remaining_words = self.bcr & 0xFFFF;
                if !only_words {
                    self.remaining_blocks = self.bcr >> 16;
                }
            }
            SyncMode::LinkedList | SyncMode::Reserved => {
                self.remaining_words = 0;
                self.remaining_blocks = 0;
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DMAControllerState {
    channels: [DMAChannelState; 7],
    dpcr: u32,
    dpcr_changed: bool,
    chcr_changed: bool,
    dcir: u32,
    priorities: [(usize, usize, bool); 8],
    irq_flags: u8,
    reg_f8: u32,
    reg_fc: u32,
    dma_in_progress_on_channel: Option<usize>,
    dma_enabled: bool,
    dma_pending_cycles: usize,
    // `rearbitrate` is not saved, to keep the snapshot format compatible: it's set to true on restore
}

impl SnapshotAware for DMAController {
    type State = DMAControllerState;

    fn snapshot(&self) -> DMAControllerState {
        DMAControllerState {
            channels: std::array::from_fn(|i| self.channels[i].snapshot()),
            dpcr: self.dpcr,
            dpcr_changed: self.dpcr_changed,
            chcr_changed: self.chcr_changed,
            dcir: self.dcir,
            priorities: self.priorities,
            irq_flags: self.irq_flags,
            reg_f8: self.reg_f8,
            reg_fc: self.reg_fc,
            dma_in_progress_on_channel: self.dma_in_progress_on_channel,
            dma_enabled: self.dma_enabled,
            dma_pending_cycles: self.dma_pending_cycles,
        }
    }

    fn restore(&mut self, state: DMAControllerState) {
        for (i, ch_state) in state.channels.into_iter().enumerate() {
            self.channels[i].restore(ch_state);
        }
        self.dpcr = state.dpcr;
        self.dpcr_changed = state.dpcr_changed;
        self.chcr_changed = state.chcr_changed;
        self.dcir = state.dcir;
        self.priorities = state.priorities;
        self.irq_flags = state.irq_flags;
        self.reg_f8 = state.reg_f8;
        self.reg_fc = state.reg_fc;
        self.dma_in_progress_on_channel = state.dma_in_progress_on_channel;
        self.dma_enabled = state.dma_enabled;
        self.dma_pending_cycles = state.dma_pending_cycles;
        // safe value: the next step re-runs the priority arbitration
        self.rearbitrate = true;
    }
}

impl SnapshotAware for DMAChannel {
    type State = DMAChannelState;

    fn snapshot(&self) -> DMAChannelState {
        DMAChannelState {
            id: self.id,
            madr: self.madr,
            madr_read: self.madr_read,
            bcr: self.bcr,
            chcr: self.chcr,
            enabled: self.enabled,
            bus_error: self.bus_error,
            sync_mode: self.sync_mode,
            transfer_direction: self.transfer_direction,
            remaining_words: self.remaining_words,
            remaining_blocks: self.remaining_blocks,
            waiting_next_block: self.waiting_next_block,
            chopping_window_words: self.chopping_window_words,
            chopping_window_cycles: self.chopping_window_cycles,
            linked_list_header: self.linked_list_header,
            header_in_a_row_count: self.header_in_a_row_count,
            cycles_per_word: self.cycles_per_word,
        }
    }

    fn restore(&mut self, state: DMAChannelState) {
        self.id = state.id;
        self.madr = state.madr;
        self.madr_read = state.madr_read;
        self.bcr = state.bcr;
        self.chcr = state.chcr;
        self.enabled = state.enabled;
        self.bus_error = state.bus_error;
        self.sync_mode = state.sync_mode;
        self.transfer_direction = state.transfer_direction;
        self.remaining_words = state.remaining_words;
        self.remaining_blocks = state.remaining_blocks;
        self.waiting_next_block = state.waiting_next_block;
        self.chopping_window_words = state.chopping_window_words;
        self.chopping_window_cycles = state.chopping_window_cycles;
        self.linked_list_header = state.linked_list_header;
        self.header_in_a_row_count = state.header_in_a_row_count;
        self.cycles_per_word = state.cycles_per_word;
        // bit 28 is cleared when the transfer begins and bit 24 when it completes:
        // an active channel without trigger has already started
        self.started = self.is_active() && (self.chcr & (1 << 28)) == 0;
    }
}
/*
1F8010F0h - DPCR - DMA Control Register (R/W)
  0-2   DMA0, MDECin  Priority      (0..7; 0=Highest, 7=Lowest)
  3     DMA0, MDECin  Master Enable (0=Disable, 1=Enable)
  4-6   DMA1, MDECout Priority      (0..7; 0=Highest, 7=Lowest)
  7     DMA1, MDECout Master Enable (0=Disable, 1=Enable)
  8-10  DMA2, GPU     Priority      (0..7; 0=Highest, 7=Lowest)
  11    DMA2, GPU     Master Enable (0=Disable, 1=Enable)
  12-14 DMA3, CDROM   Priority      (0..7; 0=Highest, 7=Lowest)
  15    DMA3, CDROM   Master Enable (0=Disable, 1=Enable)
  16-18 DMA4, SPU     Priority      (0..7; 0=Highest, 7=Lowest)
  19    DMA4, SPU     Master Enable (0=Disable, 1=Enable)
  20-22 DMA5, PIO     Priority      (0..7; 0=Highest, 7=Lowest)
  23    DMA5, PIO     Master Enable (0=Disable, 1=Enable)
  24-26 DMA6, OTC     Priority      (0..7; 0=Highest, 7=Lowest)
  27    DMA6, OTC     Master Enable (0=Disable, 1=Enable)
  28-30 CPU memory access priority  (0..7; 0=Highest, 7=Lowest)
  31    No effect, should be CPU memory access enable (R/W)

 */
pub struct DMAController {
    channels: [DMAChannel; 7],
    dpcr: u32,
    dpcr_changed: bool,
    chcr_changed: bool,
    dcir: u32,
    priorities: [(usize, usize,bool); 8], // id,priority,enabled
    irq_flags: u8,
    reg_f8: u32,
    reg_fc: u32,
    dma_in_progress_on_channel: Option<usize>,
    dma_enabled: bool,
    dma_pending_cycles: usize,
    // set when the channel owning the bus leaves it (LeaveBus or end of a block):
    // the next step must re-run the priority arbitration instead of resuming the same channel
    rearbitrate: bool,
}

impl Resettable for DMAController {
    fn reset_component(&mut self, hard_reset: bool) {
        self.dpcr = 0x07654321;
        self.dpcr_changed = false;
        self.chcr_changed = false;
        self.dcir = 0;
        self.irq_flags = 0;
        self.reg_f8 = 0;
        self.reg_fc = 0;
        self.dma_in_progress_on_channel = None;
        self.dma_enabled = false;
        self.dma_pending_cycles = 0;
        self.rearbitrate = false;
        self.priorities = std::array::from_fn(|i| (7 - i, 7 - i,false));
        self.channels.iter_mut().for_each(|c| c.reset_component(hard_reset));
        info!("DMAController reset done");
    }
}

impl DMAController {
    pub fn new() -> Self {
        Self {
            channels: std::array::from_fn(DMAChannel::new),
            dpcr: 0x07654321,
            dpcr_changed: false,
            chcr_changed: false,
            dcir: 0,
            priorities: std::array::from_fn(|i| (7 - i, 7 - i,false)),
            irq_flags: 0,
            reg_f8: 0,
            reg_fc: 0,
            dma_in_progress_on_channel: None,
            dma_enabled: false,
            dma_pending_cycles: 0,
            rearbitrate: false,
        }
    }

    pub fn read_dpcr(&self) -> u32 {
        self.dpcr
    }

    pub fn write_dpcr(&mut self,value:u32) {
        debug!("DMA write dpcr {:08X}",value);
        self.dpcr = value;
        self.dma_enabled = false;
        let mut value = value;
        for ch in 0..8 {
            let pr = (value & 7) as usize;
            value >>= 3;
            let enabled = (value & 1) != 0;
            self.dma_enabled |= enabled;
            value >>= 1;
            if ch < 7 {
                self.channels[ch].enabled = enabled;
                debug!("DMA channel #{} enabled={} priority={}",ch,enabled,pr);
            }
            else {
                debug!("DMA CPU priority={}",pr);
            }
            self.priorities[ch] = (ch,pr,enabled);
        }
        //self.priorities.sort_by(|a,b| a.2.cmp(&b.2).reverse().then(a.1.cmp(&b.1)).then(a.0.cmp(&b.0))); // sort by enabled, then priority, then id
        self.priorities.sort_by_key(|&(ch, pr, enabled)| {
            (
                !enabled, // false (enabled) first, true (disabled) then
                pr,       // lowest priority first
                std::cmp::Reverse(ch), // highest channel first
            )
        });
        self.dpcr_changed = true;
        debug!("DMA channels priorities: {:?}",self.priorities)
    }

    pub fn read_dicr(&self) -> u32 {
        let mut dcir = self.dcir & !(0x7F << 24); // clear 24-30 bits
        dcir |= (self.irq_flags as u32) << 24;
        // Bit 31 is a simple readonly flag that follows the following rules:
        //   IF b15=1 OR (b23=1 AND (b16-22 AND b24-30)>0) THEN b31=1 ELSE b31=0
        let b31_cond = (dcir & (1 << 15) != 0) || (self.is_irq_master_enabled() && self.is_irq_pending());
        dcir | (b31_cond as u32) << 31
    }

    #[inline]
    fn irq_mask(&self) -> u8 {
        // 16-22 Channel 0-6 interrupt mask. If enabled, channels cause interrupts as per bits 0-6.
        ((self.dcir >> 16) & 0x7F) as u8
    }

    #[inline]
    fn irq_control_channel(&self,channel:usize) -> IrqDMAType {
        if self.dcir & (1 << channel) != 0 {
            IrqDMAType::BlockComplete
        }
        else {
            IrqDMAType::EntireTransferComplete
        }
    }

    #[inline]
    fn is_irq_channel_enabled(&self,channel:usize) -> bool {
        (self.irq_mask() & (1 << channel)) != 0
    }

    #[inline]
    fn is_irq_master_enabled(&self) -> bool {
        self.dcir & (1 << 23) != 0
    }

    #[inline]
    fn is_irq_pending(&self) -> bool {
        self.is_irq_master_enabled() && (self.irq_mask() & self.irq_flags) != 0
    }

    #[inline]
    fn set_irq_for_channel(&mut self,channel:usize) {
        self.irq_flags |= 1 << channel
    }

    #[inline]
    fn check_irq(&self,irq_handler:&mut IrqHandler) {
        if self.is_irq_pending() {
            irq_handler.set_irq(InterruptType::DMA);
        }
    }

    #[inline]
    fn set_bus_error(&mut self) {
        self.dcir |= 1 << 15;
    }

    /*
    1F8010F4h - DICR - DMA Interrupt Register (R/W)
      0-6   Controls channel 0-6 completion interrupts in bits 24-30.
            When 0, an interrupt only occurs when the entire transfer completes.
            When 1, interrupts can occur for every slice and linked-list transfer.
            No effect if the interrupt is masked by bits 16-22.
      7-14  Unused
      15    Bus error flag. Raised when transferring to/from an address outside of RAM. Forces bit 31. (R/W)
      16-22 Channel 0-6 interrupt mask. If enabled, channels cause interrupts as per bits 0-6.
      23    Master channel interrupt enable.
      24-30 Channel 0-6 interrupt flags. (R, write 1 to reset)
      31    Master interrupt flag (R)
    IRQ flags in bit (24+n) are set upon DMAn completion - but caution - they are set ONLY if enabled in bit (16+n) (unlike interrupt flags in I_STAT, which are always set regardless of whether the respective IRQ is masked).
    Bit 31 is a simple readonly flag that follows the following rules:
      IF b15=1 OR (b23=1 AND (b16-22 AND b24-30)>0) THEN b31=1 ELSE b31=0
    Upon 0-to-1 transition of Bit 31, the IRQ3 flag in I_STAT gets set.
    Bits 24-30 are acknowledged (reset to zero) when writing a "1" to that bits (and additionally, IRQ3 must be acknowledged via I_STAT).
     */
    pub fn write_dicr(&mut self,value:u32) {
        self.dcir = value & 0x7FFFFFFF; // 31    Master interrupt flag (R)
        self.irq_flags &= !((value >> 24) & 0x7F) as u8; // 24-30 Channel 0-6 interrupt flags. (R, write 1 to reset)
        debug!("DMA write interrupt register {:08X} irq_flags={:02X}",value,self.irq_flags);
    }

    pub fn read_madr(&self,channel:usize) -> u32 {
        self.channels[channel].read_madr()
    }
    pub fn write_madr(&mut self,channel:usize,value:u32) {
        self.channels[channel].write_madr(value);
    }
    pub fn read_bcr(&self,channel:usize) -> u32 {
        self.channels[channel].read_bcr()
    }
    pub fn write_bcr(&mut self,channel:usize,value:u32) {
        self.channels[channel].write_bcr(value);
    }
    pub fn read_chcr(&self,channel:usize) -> u32 {
        self.channels[channel].read_chcr()
    }
    pub fn write_chcr(&mut self,channel:usize,value:u32) {
        self.channels[channel].write_chcr(value);
        self.chcr_changed = true;
    }
    pub fn read_reg_f8(&self) -> u32 {
        self.reg_f8
    }
    pub fn write_reg_f8(&mut self,value:u32) {
        self.reg_f8 = value;
    }
    pub fn read_reg_fc(&self) -> u32 {
        self.reg_fc
    }
    pub fn write_reg_fc(&mut self,value:u32) {
        self.reg_fc = value;
    }

    /// First half of a DMA step: it handles the cases that don't need to access any device.
    /// Returns `Some(dma_in_progress)` if the step is completed, `None` if [`Self::do_dma_for_cpu_cycles`] must be called.
    /// Splitting the step lets the caller build the [`DmaCtx`] only when a transfer can really happen.
    #[inline(always)]
    pub fn consume_pending_cycles(&mut self,cpu_cycles:usize) -> Option<bool> {
        if self.dma_pending_cycles > 0 {
            self.dma_pending_cycles = self.dma_pending_cycles.saturating_sub(cpu_cycles);
            if self.dma_pending_cycles > 0 {
                return Some(true);
            }
        }
        if !self.dma_enabled {
            return Some(false);
        }
        None
    }

    /// Second half of a DMA step: must be called only when [`Self::consume_pending_cycles`] returned `None`.
    pub fn do_dma_for_cpu_cycles(&mut self,mut cpu_cycles:usize,ctx:&mut DmaCtx,irq_handler:&mut IrqHandler) -> bool {
        let mut dma_in_progress = false;

        while cpu_cycles > 0 {
            let (dma, cycles_done) = self.do_dma(ctx, irq_handler);
            dma_in_progress |= dma;
            if cpu_cycles >= cycles_done {
                cpu_cycles -= cycles_done;
            }
            else {
                self.dma_pending_cycles = cycles_done - cpu_cycles;
                break;
            }
            if self.dma_in_progress_on_channel.is_none() {
                break; // if no channel is in progress, exit, because nothing can happen to change dma settings
            }
        }
        dma_in_progress
    }
    #[inline]
    fn is_changed(&self) -> bool {
        self.dpcr_changed || self.chcr_changed
    }

    /// Returns the highest priority channel ready to transfer, if any. `is_ready` tells if a channel is ready.
    fn arbitrate(&self,is_ready: impl Fn(&DMAChannel) -> bool) -> Option<usize> {
        for &(channel, _,enabled) in &self.priorities {
            if channel == 7 || !enabled {
                // CPU priority is not emulated
                continue; // TODO
            }
            if is_ready(&self.channels[channel]) {
                return Some(channel);
            }
        }
        None
    }

    #[inline(always)]
    fn do_dma(&mut self,ctx:&mut DmaCtx,irq_handler:&mut IrqHandler) -> (bool,usize) {
        let mut dma_cycles = 1;
        let channel_in_progress = match self.dma_in_progress_on_channel {
            // the owner is still transferring: no need to arbitrate again
            Some(channel_in_progress) if !self.is_changed() && !self.rearbitrate => channel_in_progress,
            previous_owner => {
                self.dpcr_changed = false;
                self.chcr_changed = false;
                self.rearbitrate = false;
                // check if some channel is ready to start/resume DMA according to priorities
                let devices: &DmaCtx = ctx;
                match self.arbitrate(|channel| channel.is_ready(devices)) {
                    Some(channel) => {
                        // the word cost is paid only when the bus changes owner (same timing as before)
                        if previous_owner != Some(channel) {
                            dma_cycles = self.channels[channel].get_cycles_per_word();
                            debug!("DMA found channel to activate: #{channel} mode={:?} words={} blocks={}",self.channels[channel].sync_mode,self.channels[channel].remaining_words,self.channels[channel].remaining_blocks);
                        }
                        self.dma_in_progress_on_channel = Some(channel);
                        channel
                    }
                    None => {
                        // nobody is ready: release the bus, a waiting channel must not keep it
                        self.dma_in_progress_on_channel = None;
                        return (false,0); // no DMA in progress
                    }
                }
            }
        };

        // do_dma
        let dma_result = self.channels[channel_in_progress].do_dma(ctx,irq_handler);
        // check bus error
        if self.channels[channel_in_progress].get_bus_error() {
            self.set_bus_error();
        }
        let dma_in_progress = match dma_result {
            DMAResult::InProgress => true,
            DMAResult::LeaveBus => {
                // the channel gives up the bus: next step another (or the same) channel can be chosen
                self.rearbitrate = true;
                false
            }
            DMAResult::Finished => {
                if matches!(self.irq_control_channel(channel_in_progress),IrqDMAType::EntireTransferComplete) && self.is_irq_channel_enabled(channel_in_progress) {
                    self.set_irq_for_channel(channel_in_progress);
                    self.check_irq(irq_handler);
                }
                debug!("DMA channel #{} transfer completed",channel_in_progress);

                self.dma_in_progress_on_channel = None;
                false
            }
            DMAResult::BlockFinished(last_block,words) => {
                //dma_cycles *= words; // breaks Final Doom
                if ((last_block && matches!(self.irq_control_channel(channel_in_progress),IrqDMAType::EntireTransferComplete)) || matches!(self.irq_control_channel(channel_in_progress),IrqDMAType::BlockComplete)) && self.is_irq_channel_enabled(channel_in_progress) {
                    self.set_irq_for_channel(channel_in_progress);
                    self.check_irq(irq_handler);
                }
                debug!("DMA channel #{} block{} completed [dma_cycles={dma_cycles}]",channel_in_progress,if last_block {" (last block)"} else {""});

                if last_block {
                    self.dma_in_progress_on_channel = None;
                }
                else {
                    // between two blocks the channel waits for DREQ: let the arbitration choose again
                    self.rearbitrate = true;
                }
                false
            }
        };

        (dma_in_progress,dma_cycles)
    }


}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_are_mapped_to_the_right_port() {
        let expected = [DmaPort::MDecIn, DmaPort::MDecOut, DmaPort::Gpu, DmaPort::CdRom, DmaPort::Spu, DmaPort::Pio, DmaPort::Otc];
        for (id, port) in expected.iter().enumerate() {
            assert_eq!(channel_port(id), *port);
        }
    }

    #[test]
    fn cycles_per_word_match_previous_device_values() {
        // values previously returned by DmaDevice::dma_cycles_per_word
        let expected = [1, 1, 1, 1, 4, 1, 1];
        let controller = DMAController::new();
        for (id, cycles) in expected.iter().enumerate() {
            assert_eq!(controller.channels[id].get_cycles_per_word(), *cycles, "channel #{id}");
        }
    }

    #[test]
    fn disabled_controller_does_not_need_devices() {
        let mut controller = DMAController::new();
        assert_eq!(controller.consume_pending_cycles(10), Some(false));
        controller.dma_pending_cycles = 5;
        assert_eq!(controller.consume_pending_cycles(2), Some(true));
        assert_eq!(controller.dma_pending_cycles, 3);
    }

    fn channel_port(id: usize) -> DmaPort {
        DMAChannel::new(id).port
    }

    const ACTIVE: u32 = 1 << 24;
    const TRIGGER: u32 = 1 << 28;
    const SLICE: u32 = 1 << 9;
    const CHOPPING: u32 = 0x100;

    /// Same state change done by DMAChannel::do_dma when the transfer begins
    fn begin(channel: &mut DMAChannel) {
        channel.chcr &= !TRIGGER;
        channel.started = true;
    }

    #[test]
    fn manual_transfer_is_resumable_after_trigger_is_consumed() {
        let mut controller = DMAController::new();
        controller.write_dpcr(0x0000_B000); // CDROM enabled, priority 3
        controller.write_bcr(3, 0x0001_0200);
        controller.write_chcr(3, ACTIVE | TRIGGER | CHOPPING);
        assert!(controller.channels[3].is_ready_with(true, true));

        begin(&mut controller.channels[3]);
        // another channel's CHCR write must not affect the CDROM transfer
        controller.write_chcr(2, ACTIVE | SLICE | 1);
        assert!(controller.channels[3].is_ready_with(true, true), "started Manual transfer must be resumable without trigger");
        assert!(!controller.channels[3].is_ready_with(false, true), "device not ready");
    }

    #[test]
    fn manual_transfer_needs_trigger_to_begin() {
        let mut controller = DMAController::new();
        controller.write_dpcr(0x0000_B000);
        controller.write_chcr(3, ACTIVE);
        assert!(!controller.channels[3].is_ready_with(true, true));
    }

    #[test]
    fn completed_or_rewritten_transfer_is_not_ready() {
        let mut controller = DMAController::new();
        controller.write_dpcr(0x0000_B000);
        controller.write_chcr(3, ACTIVE | TRIGGER);
        begin(&mut controller.channels[3]);
        controller.channels[3].transfer_completed();
        assert!(!controller.channels[3].started);
        assert!(!controller.channels[3].is_ready_with(true, true));

        controller.write_chcr(3, ACTIVE | TRIGGER);
        begin(&mut controller.channels[3]);
        controller.write_chcr(3, ACTIVE); // rewrite without trigger
        assert!(!controller.channels[3].started);
        assert!(!controller.channels[3].is_ready_with(true, true));
    }

    #[test]
    fn slice_waits_for_dreq_between_blocks() {
        let mut controller = DMAController::new();
        controller.write_dpcr(0x0000_0900); // GPU enabled, priority 1
        controller.write_bcr(2, 0x0004_0010);
        controller.write_chcr(2, ACTIVE | SLICE | 1);
        assert!(controller.channels[2].is_ready_with(true, false), "first block does not wait for DREQ");

        controller.channels[2].waiting_next_block = true;
        assert!(!controller.channels[2].is_ready_with(true, false));
        assert!(controller.channels[2].is_ready_with(true, true));
    }

    #[test]
    fn arbitration_follows_priority_readiness_and_enable() {
        let mut controller = DMAController::new();
        controller.write_dpcr(0x0000_B900); // GPU priority 1, CDROM priority 3, both enabled
        controller.write_chcr(2, ACTIVE | SLICE | 1);
        controller.write_chcr(3, ACTIVE | TRIGGER);

        assert_eq!(controller.arbitrate(|c| c.is_ready_with(true, true)), Some(2));
        // GPU not ready: CDROM can use the bus
        assert_eq!(controller.arbitrate(|c| c.is_ready_with(c.id != 2, true)), Some(3));
        // nobody ready
        assert_eq!(controller.arbitrate(|c| c.is_ready_with(false, true)), None);

        // GPU disabled through DPCR in the middle of a transfer
        controller.write_dpcr(0x0000_B000);
        assert_eq!(controller.arbitrate(|c| c.is_ready_with(true, true)), Some(3));
    }

    #[test]
    fn started_flag_is_derived_on_restore() {
        // transfer begun: active, trigger consumed
        let mut channel = DMAChannel::new(3);
        channel.chcr = ACTIVE;
        let mut restored = DMAChannel::new(3);
        restored.restore(channel.snapshot());
        assert!(restored.started);

        // transfer not begun yet: trigger still set
        channel.chcr = ACTIVE | TRIGGER;
        restored.restore(channel.snapshot());
        assert!(!restored.started);

        // transfer completed
        channel.chcr = 0;
        restored.restore(channel.snapshot());
        assert!(!restored.started);
    }

    #[test]
    fn snapshot_format_is_unchanged() {
        // same serialized size as the format before the `started`/`rearbitrate` fields were introduced:
        // old snapshots must still be readable
        let controller = DMAController::new();
        let channel_size = bincode::serialized_size(&controller.channels[0].snapshot()).unwrap();
        assert_eq!(channel_size, 76);
        let mut restored = DMAController::new();
        restored.restore(controller.snapshot());
        assert!(restored.rearbitrate);
    }
}
