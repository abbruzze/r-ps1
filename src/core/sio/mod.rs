use crate::core::clock::{Clock, EventType};
use crate::core::config::Config;
use crate::core::controllers::{Controller, ControllerState};
use crate::core::interrupt::{InterruptType, IrqHandler};
use crate::core::snapshot::SnapshotAware;
use crate::core::{CPU_CLOCK, Resettable};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use tracing::{debug, info, warn};

// some attempts here...
//const TX_RX_DATA_CYCLES : usize = 10; //(10 * CPU_CLOCK / 250_000) as u64; // 8 bit sent + 8 bit received at 250 kbps
/*
 /ACK arrives some time after the byte has been transferred (from DuckStation, measured by JaCzekanski):
 ACK delay is ~338 ticks for controllers (DuckStation uses 450), memory cards respond faster, ~170 ticks.
 The received byte is already in the RX FIFO when /ACK (and the IRQ) arrives.
 */
const PAD_ACK_DELAY_CYCLES : u64 = 450;
const MEMCARD_ACK_DELAY_CYCLES : u64 = 170;
/*
 On hardware /ACK stays low for ~96 cycles only, and SIO_STAT.7 follows the line.
 A game polling SIO_STAT.7 can miss such a short pulse when an interrupt arrives in between
 (seen in Destruction Derby 2: pad transfers aborted at random bytes, the game pauses).
 Like DuckStation, SIO_STAT.7 is latched instead: it stays set until SIO_STAT is read.
 */
// aborted pad transfers logged before throttling
const ABORTED_TRANSFER_LOG_LIMIT : u64 = 10;
/*
SIO_TX_DATA Notes
The hardware can hold (almost) 2 bytes in the TX direction (one being currently transferred, and, once when the start bit was sent, another byte can be stored in SIO_TX_DATA). When writing to SIO_TX_DATA, both SIO_STAT.0 and SIO_STAT.2 become zero.
As soon as the transfer starts, SIO_STAT.0 becomes set (indicating that one can write a new byte to SIO_TX_DATA; although the transmission is still busy). As soon as the transfer of the most recently written byte ends, SIO_STAT.2 becomes set.

SIO_RX_DATA Notes
The hardware can hold 8 bytes in the RX direction (when receiving further byte(s) while the RX FIFO is full, then the last FIFO entry will by overwritten by the new byte, and SIO_STAT.4 gets set;
the hardware does NOT automatically disable RTS when the FIFO becomes full). The RX FIFO overrun flag is not accessible on SIO0.
Data can be read from SIO_RX_DATA when SIO_STAT.1 is set, that flag gets automatically cleared after reading from SIO_RX_DATA (unless there are still further bytes in the RX FIFO).
Note: The hardware does always store incoming data in RX FIFO (even when Parity or Stop bits are invalid).
Note: A 16bit read allows to read two FIFO entries at once; nethertheless, it removes only ONE entry from the FIFO.
On the contrary, a 32bit read DOES remove FOUR entries (although, there's nothing that'd indicate if the FIFO did actually contain four entries).
Reading from Empty RX FIFO returns either the most recently received byte or zero (the hardware stores incoming data in ALL unused FIFO entries; eg. if five entries are used,
then the data gets stored thrice, after reading 6 bytes, the FIFO empty flag gets set, but nethertheless, the last byte can be read two more times, but doing further reads returns 00h).
 */
pub struct SIO0 {
    baud: u16,
    mode: u16,
    controllers: [Controller;2],
    selected_device: Option<u8>,
    irq: bool,
    ctrl: u16,
    tx_data: VecDeque<(u8,u8)>, // data, TXEN latched at write time (front = byte in transfer when !tx_idle)
    rx_fifo: VecDeque<u8>,
    tx_idle:bool,
    ack_asserted: bool,
    timer_target_timestamp: u64,
    response_cycles: Option<u64>,
    // diagnostics only, not part of the snapshot
    aborted_transfers: u64,
}

#[derive(Serialize,Deserialize)]
pub struct SIO0State {
    baud: u16,
    mode: u16,
    controllers_state: [ControllerState;2],
    selected_device: Option<u8>,
    irq: bool,
    ctrl: u16,
    tx_data: VecDeque<(u8,u8)>, // data, TXEN latched at write time (front = byte in transfer when !tx_idle)
    rx_fifo: VecDeque<u8>,
    tx_idle:bool,
    ack_asserted: bool,
    timer_target_timestamp: u64,
    response_cycles: Option<u64>,
}

impl SnapshotAware for SIO0 {
    type State = SIO0State;

    fn snapshot(&self) -> SIO0State {
        SIO0State {
            baud: self.baud,
            mode: self.mode,
            controllers_state: [
                self.controllers[0].snapshot(),
                self.controllers[1].snapshot()
            ],
            selected_device: self.selected_device,
            irq: self.irq,
            ctrl: self.ctrl,
            tx_data: self.tx_data.clone(),
            rx_fifo: self.rx_fifo.clone(),
            tx_idle: self.tx_idle,
            ack_asserted: self.ack_asserted,
            timer_target_timestamp: self.timer_target_timestamp,
            response_cycles: self.response_cycles,
        }
    }

    fn restore(&mut self, state: SIO0State) {
        self.baud = state.baud;
        self.mode = state.mode;
        self.controllers[0].restore(state.controllers_state[0].clone());
        self.controllers[1].restore(state.controllers_state[1].clone());
        self.selected_device = state.selected_device;
        self.irq = state.irq;
        self.ctrl = state.ctrl;
        self.tx_data = state.tx_data;
        self.rx_fifo = state.rx_fifo;
        self.tx_idle = state.tx_idle;
        self.ack_asserted = state.ack_asserted;
        self.timer_target_timestamp = state.timer_target_timestamp;
        self.response_cycles = state.response_cycles;
    }
}

impl Resettable for SIO0 {
    fn reset_component(&mut self, _hard_reset: bool) {
        self.baud = 0;
        self.mode = 0;
        for controller in &mut self.controllers {
            controller.reset_component(_hard_reset);
        }
        self.selected_device = None;
        self.irq = false;
        self.ctrl = 0;
        self.tx_data.clear();
        self.rx_fifo.clear();
        self.tx_idle = true;
        self.ack_asserted = false;
        self.timer_target_timestamp = 0;
        info!("SIO0 reset done");
    }
}

impl SIO0 {
    pub fn new(config:&Config) -> SIO0 {
        let response_cycles = config.controllers.tx_rx_cycles;
        if let Some(cycles) = response_cycles.as_ref() {
            info!("Controller tx_rx cycles forced to {} cycles",cycles);
        }

        SIO0 {
            baud: 0,
            mode: 0,
            controllers: [
                Controller::new(0,
                                config.controllers.controller_1.controller_enabled,
                                crate::core::controllers::ControllerType::from(config.controllers.controller_1.controller_type)
                ),
                Controller::new(1,
                                config.controllers.controller_2.controller_enabled,
                                crate::core::controllers::ControllerType::from(config.controllers.controller_2.controller_type)
                )
            ],
            selected_device: None,
            irq: false,
            ctrl: 0,
            tx_data: VecDeque::with_capacity(2),
            rx_fifo: VecDeque::with_capacity(8),
            tx_idle: true,
            ack_asserted: false,
            timer_target_timestamp: 0,
            response_cycles: response_cycles.map(|rc| (rc * CPU_CLOCK / 250_000) as u64),
            aborted_transfers: 0,
        }
    }

    pub fn get_controller_mut(&mut self,index:usize) -> &mut Controller {
        &mut self.controllers[index]
    }

    pub fn get_mouse_controller_mut(&mut self) -> Option<&mut Controller> {
        self.controllers.iter_mut().find(|c| c.get_type().is_mouse())
    }
    /*
    1F801048h+N*10h - SIO#_MODE (R/W) (eg. 004Eh --> 8N1 with Factor=MUL16)
      0-1   Baudrate Reload Factor     (1=MUL1, 2=MUL16, 3=MUL64) (or 0=MUL1 on SIO0, STOP on SIO1)
      2-3   Character Length           (0=5 bits, 1=6 bits, 2=7 bits, 3=8 bits)
      4     Parity Enable              (0=No, 1=Enable)
      5     Parity Type                (0=Even, 1=Odd) (seems to be vice-versa...?)
      6-7   SIO1 stop bit length       (0=Reserved/1bit, 1=1bit, 2=1.5bits, 3=2bits)
      8     SIO0 clock polarity (CPOL) (0=High when idle, 1=Low when idle)
      9-15  Not used (always zero)
    Bits 6-7 on SIO0 and bit 8 on SIO1 are always zero. On SIO0 the character length shall be set to 8, the clock polarity should be set to high-when-idle and parity should be disabled, as all controllers and memory cards expect these settings.
     */
    pub fn write_mode(&mut self,value:u16) {
        debug!("SIO0 Setting mode to {:04X}",value);
        self.mode = value;
    }
    pub fn read_mode(&self) -> u16 {
        self.mode
    }
    /*
    1F80104Eh+N*10h - SIO#_BAUD (R/W) (eg. 00DCh --> 9600 bps; when Factor=MUL16)
      0-15  Baudrate Reload value for decrementing Baudrate Timer
    The timer is decremented on every clock cycle and reloaded when writing to this register and when it reaches zero. Upon reload, the 16-bit Reload value is multiplied by the Baudrate Factor (see SIO_MODE.Bit0-1), divided by 2, and then copied to the 21-bit Baudrate Timer (SIO_MODE.Bit11-31). The resulting transfer rate can be calculated as follows:
      SIO0: BitsPerSecond = 33868800 / MIN(((Reload*Factor) AND NOT 1),1)
      SIO1: BitsPerSecond = 33868800 / MIN(((Reload*Factor) AND NOT 1),Factor)
    According to the original nocash page, the way this register works is actually slightly different for SIO0 vs. SIO1:
      SIO0_BAUD is multiplied by Factor, and does then elapse "2" times per bit.
      SIO1_BAUD is NOT multiplied, and, instead, elapses "2*Factor" times per bit.
    The standard baud rate for SIO0 devices, including both controllers and memory cards, is ~250 kHz, with SIO0_BAUD being set to 0088h (serial clock high for 44h cycles then low for 44h cycles).
     */
    pub fn write_baud(&mut self,value:u16) {
        debug!("SIO0 Setting baud to {:04X}",value);
        self.baud = value;
    }
    pub fn read_baud(&self) -> u16 {
        self.baud
    }

    /*
    1F80104Ah+N*10h - SIO#_CTRL (R/W)
      0     TX Enable (TXEN)      (0=Disable, 1=Enable)
      1     DTR Output Level      (0=Off, 1=On)
      2     RX Enable (RXEN)      (SIO1: 0=Disable, 1=Enable)  ;Disable also clears RXFIFO
                                  (SIO0: 0=only receive when /CS low, 1=force receiving single byte)
      3     SIO1 TX Output Level  (0=Normal, 1=Inverted, during Inactivity & Stop bits)
      4     Acknowledge           (0=No change, 1=Reset SIO_STAT.Bits 3,4,5,9)      (W)
      5     SIO1 RTS Output Level (0=Off, 1=On)
      6     Reset                 (0=No change, 1=Reset most registers to zero) (W)
      7     SIO1 unknown?         (read/write-able when FACTOR non-zero) (otherwise always zero)
      8-9   RX Interrupt Mode     (0..3 = IRQ when RX FIFO contains 1,2,4,8 bytes)
      10    TX Interrupt Enable   (0=Disable, 1=Enable) ;when SIO_STAT.0-or-2 ;Ready
      11    RX Interrupt Enable   (0=Disable, 1=Enable) ;when N bytes in RX FIFO
      12    DSR Interrupt Enable  (0=Disable, 1=Enable) ;when SIO_STAT.7  ;DSR high or /ACK low
      13    SIO0 port select      (0=port 1, 1=port 2) (/CS pulled low when bit 1 set)
      14-15 Not used              (always zero)
    On SIO0, DTR is wired to the /CS pin on the controller and memory card ports; bit 1 will pull (assert) /CS low when set. Bit 13 is used to select which port's /CS shall be asserted (all other signals are wired in parallel).
    Bit 2 behaves differently on SIO0: when not set, incoming data will be ignored unless bit 1 is also set. When set, data will be received regardless of whether /CS is asserted, however bit 2 will be automatically cleared after a byte is received.
    Note that some emulators do not implement all SIO0 interrupts, as the kernel's controller driver only ever uses the DSR (/ACK) interrupt.
     */
    pub fn write_ctrl(&mut self,value:u16,clock:&mut Clock) {
        let prev_dtr_on = self.ctrl & 0x02 != 0;

        self.ctrl = value & !0x50;
        if (value & 0x10) != 0 {
            // Acknowledge resets SIO_STAT bits 3,4,5,9 only: bit 7 (/ACK) is not affected
            self.irq = false;
            self.ctrl &= !0x10;
        }

        let dtr_on = self.ctrl & 0x02 != 0;
        let device = ((value >> 13) & 1) as u8;

        // /CS goes high on the previously selected device: an ACK still in flight is lost
        if let Some(prev) = self.selected_device && (!dtr_on || prev != device) {
            self.check_aborted_transfer(prev);
            self.cancel_ack(clock);
        }

        let new_selected_device = if dtr_on {
            if !prev_dtr_on || self.selected_device != Some(device) { // /CS -> high -> low
                debug!("New device #{device} selected and reset");
                self.controllers[device as usize].reset();
                Some(device)
            }
            else {
                self.selected_device
            }
        }
        else {
            if let Some(device) = self.selected_device {
                debug!("Device #{device} deselected");
            }
            None
        };

        self.selected_device = new_selected_device;

        if (value & 0x40) != 0 {
            self.irq = false;
            self.write_mode(0x0C);
            // Reset clears both FIFOs: stale RX bytes would misalign the next controller response.
            // The pending transfer event is cancelled too, so it cannot complete on an empty TX FIFO.
            self.rx_fifo.clear();
            self.tx_data.clear();
            clock.cancel(EventType::SIO0Byte);
            if let Some(prev) = self.selected_device {
                self.check_aborted_transfer(prev);
            }
            self.cancel_ack(clock);
            self.selected_device = None;
            self.tx_idle = true;
            // for controller in &mut self.controllers {
            //     controller.reset();
            // }
            //self.ack_asserted = false;
            debug!("SIO0 reset");
        }

        // a byte written while TXEN was off starts as soon as TXEN is set
        self.try_start_transfer(clock);

        debug!("SI0 write_ctrl selected device: {:?} ctrl={:02X}",self.selected_device,value);
    }

    pub fn read_ctrl(&self) -> u16 {
        self.ctrl
    }
    /*
    Writing to this register starts a transfer (if, or as soon as, TXEN=1 and CTS=on and SIO_STAT.2=Ready). Writing to this register while SIO_STAT.0=Busy causes the old value to be overwritten.
    The "TXEN=1" condition is a bit more complex: Writing to SIO_TX_DATA latches the current TXEN value, and the transfer DOES start if the current TXEN value OR the latched TXEN value is set
    (ie. if TXEN gets cleared after writing to SIO_TX_DATA, then the transfer may STILL start if the old latched TXEN value was set; this appears for SIO transfers in Wipeout 2097).
     */
    pub fn write_tx_data(&mut self,data:u8,clock:&mut Clock) {
        // the second field of a TX FIFO entry is the TXEN value latched at write time
        let txen = (self.ctrl & 0x01) != 0;
        debug!("SIO0 Writing data {:02X} sel={:?} txen={txen}",data,self.selected_device);
        // the latched /ACK belongs to the previous byte
        self.ack_asserted = false;
        if self.tx_not_started_count() > 0 {
            // Writing to this register while SIO_STAT.0=Busy causes the old value to be overwritten
            let pending = self.tx_data.back_mut().unwrap();
            debug!("SIO0 TX overwriting pending byte {:02X} with {:02X}",pending.0,data);
            *pending = (data,txen as u8);
        }
        else {
            self.tx_data.push_back((data,txen as u8));
        }
        self.try_start_transfer(clock);
    }

    /// Number of bytes written to TX_DATA whose transfer has not started yet (0 or 1).
    /// When a transfer is in progress, its byte is the front of `tx_data`.
    #[inline]
    fn tx_not_started_count(&self) -> usize {
        self.tx_data.len().saturating_sub(if self.tx_idle { 0 } else { 1 })
    }

    /// Starts the transfer of the next byte, if no transfer is in progress.
    /// The transfer starts if the current TXEN value OR the latched TXEN value is set.
    fn try_start_transfer(&mut self,clock:&mut Clock) {
        if !self.tx_idle {
            return;
        }
        let txen = (self.ctrl & 0x01) != 0;
        if let Some(&(_,latched_txen)) = self.tx_data.front() && (txen || latched_txen != 0) {
            self.reschedule(clock);
        }
    }

    fn reschedule(&mut self,clock:&mut Clock) {
        self.tx_idle = false;

        let cycles = if let Some(cycles) = self.response_cycles.as_ref() {
            *cycles
        }
        else {
            // Reload Factor: 0 and 1 = MUL1 on SIO0, 2 = MUL16, 3 = MUL64
            let factor : u64 = match self.mode & 3 {
                0 | 1 => 1,
                2 => 16,
                3 => 64,
                _ => unreachable!()
            };
            // bit time = (Reload*Factor) AND NOT 1, at least 1 cycle; 8 bits per byte (0088h -> 1088 cycles)
            let bit_cycles = ((self.baud as u64 * factor) & !1).max(1);
            bit_cycles * 8
        };

        self.timer_target_timestamp = clock.current_time() + cycles;
        clock.schedule(EventType::SIO0Byte, cycles);
    }

    pub fn on_event(&mut self,event:EventType,clock:&mut Clock,interrupt_handler:&mut IrqHandler) {
        match event {
            EventType::SIO0Byte => self.on_tx_transmitted(clock),
            EventType::SIO0Ack => self.on_ack_event(interrupt_handler),
            _ => unreachable!()
        }
    }

    /// /ACK arrives: SIO_STAT.7 is latched (cleared by reading SIO_STAT) and the IRQ is raised if enabled.
    fn on_ack_event(&mut self,interrupt_handler:&mut IrqHandler) {
        self.ack_asserted = true;
        debug!("SIO0 ack signal asserted");
        if (self.ctrl & (1 << 12)) != 0 { // DSR Interrupt Enable
            self.irq = true;
            interrupt_handler.set_irq(InterruptType::ControllerMemoryCard);
        }
    }

    fn cancel_ack(&mut self,clock:&mut Clock) {
        clock.cancel(EventType::SIO0Ack);
        self.ack_asserted = false;
    }

    /// Logs (at warn level, throttled) a pad transfer interrupted by the game before the last byte:
    /// usually the game did not get the /ACK it was waiting for.
    fn check_aborted_transfer(&mut self,device:u8) {
        let controller = &self.controllers[device as usize];
        if controller.ack() && !controller.is_memory_card_selected() {
            self.aborted_transfers += 1;
            if self.aborted_transfers <= ABORTED_TRANSFER_LOG_LIMIT {
                warn!("SIO0 pad #{device} transfer aborted by the game in state {} (#{})",controller.transfer_state_name(),self.aborted_transfers);
                if self.aborted_transfers == ABORTED_TRANSFER_LOG_LIMIT {
                    warn!("SIO0 further aborted pad transfers will not be logged");
                }
            }
        }
    }

    fn on_tx_transmitted(&mut self,clock:&mut Clock) {
        // complete transfer
        self.tx_idle = true;
        let Some((tx_data,_)) = self.tx_data.pop_front() else {
            warn!("SIO0 transfer completed with an empty TX FIFO");
            return;
        };
        // the receiver is the device selected (/CS low) when the transfer completes
        match self.selected_device {
            Some(dev) => {
                let rx_data = self.controllers[dev as usize].read_byte_after_command(tx_data);
                debug!("SIO0 Transferred sel={:?} {:02X}, received {:02X}",dev,tx_data,rx_data);
                // the byte is received now, /ACK (and the IRQ) arrives later
                let acked = self.controllers[dev as usize].ack();
                if acked {
                    let delay = if self.controllers[dev as usize].is_memory_card_selected() { MEMCARD_ACK_DELAY_CYCLES } else { PAD_ACK_DELAY_CYCLES };
                    clock.cancel(EventType::SIO0Ack);
                    self.ack_asserted = false;
                    clock.schedule(EventType::SIO0Ack,delay);
                }
                self.rx_data(rx_data);
                // clear RXEN after receiving a byte
                self.ctrl &= !0x04;
            }
            None => {
                // /CS high: nobody answers (no /ACK), the data line stays high.
                // The byte is received only if RXEN forces the reception.
                if (self.ctrl & 0x04) != 0 {
                    debug!("SIO0 Transferred without device {:02X}, received FF (RXEN)",tx_data);
                    self.rx_data(0xFF);
                    self.ctrl &= !0x04;
                }
                else {
                    debug!("SIO0 Transferred without device {:02X}, nothing received",tx_data);
                }
            }
        }

        self.try_start_transfer(clock);
    }
    /*
    1F801040h+N*10h - SIO#_RX_DATA (R)
      0-7   Received Data      (1st RX FIFO entry) (oldest entry)
      8-15  Preview            (2nd RX FIFO entry)
      16-23 Preview            (3rd RX FIFO entry)
      24-31 Preview            (4th RX FIFO entry) (5th..8th cannot be previewed)
    A data byte can be read when SIO_STAT.1=1. Some emulators behave incorrectly when this register is read using a 16/32-bit memory access, so it should only be accessed as an 8-bit register.

    Reading from Empty RX FIFO returns either the most recently received byte or zero (the hardware stores incoming data in ALL unused FIFO entries;
    eg. if five entries are used, then the data gets stored thrice, after reading 6 bytes, the FIFO empty flag gets set, but nethertheless, the last byte can be read two more times, but doing further reads returns 00h).

    Note: A 16bit read allows to read two FIFO entries at once; nevertheless, it removes only ONE entry from the FIFO.
    On the contrary, a 32bit read DOES remove FOUR entries (although, there's nothing that'd indicate if the FIFO did actually contain four entries).
     */
    pub fn read_rx_data<const SIZE: usize>(&mut self) -> u32 {
        const { assert!(SIZE == 8 || SIZE == 16 || SIZE == 32); }
        let fifo_len = self.rx_fifo.len();
        let read = match SIZE {
            8 => self.rx_fifo.pop_front().unwrap_or(0x00) as u32,
            16 => {
                let mut result = (self.rx_fifo.pop_front().unwrap_or(0x00) as u32) << 8;
                result |= *self.rx_fifo.front().unwrap_or(&0) as u32;
                result
            }
            32 => {
                let mut result = 0u32;
                for _ in 0..4 {
                    result <<= 8;
                    result |= self.rx_fifo.pop_front().unwrap_or(0) as u32;
                }
                result
            }
            _ => unreachable!()
        };

        debug!("Reading[{SIZE}] from RX FIFO {read:02X} fifo_len={}",fifo_len);
        read
    }
    pub fn peek_rx_data(&self) -> u8 {
        *self.rx_fifo.get(0).unwrap_or(&0x00)
    }
    /*
    1F801044h+N*10h - SIO#_STAT (R)
      0     TX FIFO Not Full       (1=Ready for new byte)  (depends on CTS) (TX requires CTS)
      1     RX FIFO Not Empty      (0=Empty, 1=Data available)
      2     TX Idle                (1=Idle/Finished)       (depends on TXEN and on CTS)
      3     RX Parity Error        (0=No, 1=Error; Wrong Parity, when enabled) (sticky)
      4     SIO1 RX FIFO Overrun   (0=No, 1=Error; received more than 8 bytes) (sticky)
      5     SIO1 RX Bad Stop Bit   (0=No, 1=Error; Bad Stop Bit) (when RXEN)   (sticky)
      6     SIO1 RX Input Level    (0=Normal, 1=Inverted) ;only AFTER receiving Stop Bit
      7     DSR Input Level        (0=Off, 1=On) (remote DTR) ;DSR not required to be on
      8     SIO1 CTS Input Level   (0=Off, 1=On) (remote RTS) ;CTS required for TX
      9     Interrupt Request      (0=None, 1=IRQ) (See SIO_CTRL.Bit4,10-12)   (sticky)
      10    Unknown                (always zero)
      11-31 Baudrate Timer         (15-21 bit timer, decrementing at 33MHz)
    Bit 0 gets set after sending the start bit, bit 2 is set after sending all bits including the stop bit if any.
    On SIO0, DSR is wired to the /ACK pin on the controller and memory card ports; bit 7 is thus set when /ACK is low (asserted) and cleared when it is high. Bits 4-6 and 8 are always zero.
    The number of bits actually used by the baud rate timer is probably affected by the reload factor set in SIO_MODE.
     */
    /// SIO_STAT read by the CPU: clears the latched /ACK flag (bit 7) after returning it.
    pub fn read_status(&mut self,clock:&Clock) -> u32 {
        let status = self.peek_status(clock);
        self.ack_asserted = false;
        status
    }

    /// SIO_STAT without side effects (debugger)
    pub fn peek_status(&self,clock:&Clock) -> u32 {
        let mut status = 0u32;
        // bit 0 - TX Ready: no written byte is waiting to start
        if self.tx_not_started_count() == 0 {
            status |= 0x01;
        }
        // bit 1 - RX FIFO Empty
        if !self.rx_fifo.is_empty() {
            status |= 0x02;
        }
        // bit 2 - TX Idle: no transfer in progress and nothing left to send
        if self.tx_idle && self.tx_data.is_empty() {
            status |= 0x04;
        }
        // bit 7 - DSR (/ACK) Level
        if self.ack_asserted {
            status |= 0x80;
        }
        // bit 9 - IRQ Flag
        if self.irq {
            status |= 0x200;
        }
        // baud rate timer
        status |= (self.timer_target_timestamp.saturating_sub(clock.current_time()) as u32) << 11;

        status
    }
    
    #[inline]
    fn rx_data(&mut self,data:u8) {
        if self.rx_fifo.len() < 8 {
            self.rx_fifo.push_back(data);
        }
        else {
            warn!("SIO0 RX FIFO overflow, discarding data {:02X}",data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::clock::ClockConfig;

    const CTRL_TXEN: u16 = 0x0001;
    const CTRL_DTR: u16 = 0x0002;
    const CTRL_RXEN: u16 = 0x0004;
    const CTRL_RESET: u16 = 0x0040;
    const CTRL_DSR_IRQ: u16 = 0x1000;

    fn setup() -> (SIO0, Clock, IrqHandler) {
        let mut sio = SIO0::new(&Config::default());
        sio.get_controller_mut(0).set_connected(true);
        sio.write_mode(0x000D);
        sio.write_baud(0x0088);
        (sio, Clock::new(ClockConfig::NTSC), IrqHandler::new())
    }

    // advances the clock, dispatching SIO events, until no event is pending
    fn run(sio: &mut SIO0, clock: &mut Clock, irq: &mut IrqHandler) {
        for _ in 0..1000 {
            if clock.next_event_time().is_none() {
                return;
            }
            clock.advance_time(100);
            for event in clock.next_events() {
                let event_type = event.event_type;
                sio.on_event(event_type, clock, irq);
            }
        }
        panic!("SIO events never stopped");
    }

    fn rx_fifo(sio: &SIO0) -> Vec<u8> {
        sio.rx_fifo.iter().copied().collect()
    }

    #[test]
    fn byte_written_with_txen_off_starts_when_txen_is_set() {
        let (mut sio, mut clock, mut irq) = setup();
        sio.write_ctrl(CTRL_DTR, &mut clock);
        sio.write_tx_data(0x01, &mut clock);

        assert!(clock.next_event_time().is_none(), "transfer must wait for TXEN");
        let stat = sio.peek_status(&clock);
        assert_eq!(stat & 0x01, 0, "TX not ready: a byte is waiting");
        assert_eq!(stat & 0x04, 0, "TX not idle: a byte is waiting");

        sio.write_ctrl(CTRL_DTR | CTRL_TXEN, &mut clock);
        run(&mut sio, &mut clock, &mut irq);

        assert_eq!(rx_fifo(&sio), vec![0xFF]);
        assert_ne!(sio.peek_status(&clock) & 0x04, 0);
    }

    #[test]
    fn latched_txen_starts_transfer_even_if_txen_is_cleared() {
        let (mut sio, mut clock, mut irq) = setup();
        sio.write_ctrl(CTRL_DTR | CTRL_TXEN, &mut clock);
        sio.write_tx_data(0x01, &mut clock); // in transfer
        sio.write_tx_data(0x42, &mut clock); // queued with TXEN latched
        sio.write_ctrl(CTRL_DTR, &mut clock); // TXEN cleared
        run(&mut sio, &mut clock, &mut irq);

        assert_eq!(rx_fifo(&sio), vec![0xFF, 0x41]);
    }

    #[test]
    fn two_bytes_written_back_to_back_are_transferred_in_order() {
        let (mut sio, mut clock, mut irq) = setup();
        sio.write_ctrl(CTRL_DTR | CTRL_TXEN | CTRL_DSR_IRQ, &mut clock);
        sio.write_tx_data(0x01, &mut clock);
        sio.write_tx_data(0x42, &mut clock);
        // previously this scheduled two events and the third one panicked on an empty TX FIFO
        run(&mut sio, &mut clock, &mut irq);

        assert_eq!(rx_fifo(&sio), vec![0xFF, 0x41]);
        assert!(sio.tx_data.is_empty());
        assert!(sio.tx_idle);
    }

    #[test]
    fn third_byte_overwrites_the_pending_one() {
        let (mut sio, mut clock, mut irq) = setup();
        sio.write_ctrl(CTRL_DTR | CTRL_TXEN, &mut clock);
        sio.write_tx_data(0x01, &mut clock); // in transfer
        sio.write_tx_data(0x00, &mut clock); // pending
        sio.write_tx_data(0x42, &mut clock); // overwrites the pending one
        assert_eq!(sio.tx_data.len(), 2);
        run(&mut sio, &mut clock, &mut irq);

        assert_eq!(rx_fifo(&sio), vec![0xFF, 0x41]);
    }

    #[test]
    fn reset_clears_fifos_and_cancels_pending_transfer() {
        let (mut sio, mut clock, mut irq) = setup();
        sio.write_ctrl(CTRL_DTR | CTRL_TXEN, &mut clock);
        sio.write_tx_data(0x01, &mut clock);
        run(&mut sio, &mut clock, &mut irq);
        sio.write_tx_data(0x42, &mut clock); // transfer in progress
        assert_eq!(rx_fifo(&sio), vec![0xFF]);

        sio.write_ctrl(CTRL_RESET, &mut clock);
        assert!(rx_fifo(&sio).is_empty());
        assert!(sio.tx_data.is_empty());

        run(&mut sio, &mut clock, &mut irq);
        assert!(rx_fifo(&sio).is_empty(), "the cancelled transfer must not deliver a stale byte");
        assert_ne!(sio.peek_status(&clock) & 0x04, 0);
    }

    #[test]
    fn byte_takes_8_bit_times_at_250_kbps() {
        let (mut sio, mut clock, _irq) = setup();
        sio.write_ctrl(CTRL_DTR | CTRL_TXEN, &mut clock);
        sio.write_tx_data(0x01, &mut clock);
        // mode 000Dh = MUL1, baud 0088h = 136 cycles per bit
        assert_eq!(clock.next_event_time(), Some(136 * 8));
    }

    // advances the clock to `target`, dispatching SIO events
    fn run_until(sio: &mut SIO0, clock: &mut Clock, irq: &mut IrqHandler, target: u64) {
        while clock.current_time() < target {
            clock.advance_time(1);
            for event in clock.next_events() {
                let event_type = event.event_type;
                sio.on_event(event_type, clock, irq);
            }
        }
    }

    #[test]
    fn ack_arrives_after_the_received_byte_and_is_not_cleared_by_acknowledge() {
        let (mut sio, mut clock, mut irq) = setup();
        sio.write_ctrl(CTRL_DTR | CTRL_TXEN | CTRL_DSR_IRQ, &mut clock);
        sio.write_tx_data(0x01, &mut clock);

        let byte_end = 136 * 8;
        run_until(&mut sio, &mut clock, &mut irq, byte_end);
        assert_eq!(rx_fifo(&sio), vec![0xFF], "byte received at the end of the transfer");
        assert_eq!(sio.peek_status(&clock) & 0x280, 0, "no /ACK and no IRQ yet");

        run_until(&mut sio, &mut clock, &mut irq, byte_end + PAD_ACK_DELAY_CYCLES);
        assert_eq!(sio.peek_status(&clock) & 0x280, 0x280, "/ACK low and IRQ set");

        // acknowledge: IRQ flag cleared, /ACK level unchanged
        sio.write_ctrl(CTRL_DTR | CTRL_TXEN | CTRL_DSR_IRQ | 0x10, &mut clock);
        assert_eq!(sio.peek_status(&clock) & 0x280, 0x080);

        run_until(&mut sio, &mut clock, &mut irq, byte_end + PAD_ACK_DELAY_CYCLES + 10_000);
        assert_eq!(sio.peek_status(&clock) & 0x080, 0x080, "/ACK stays latched until SIO_STAT is read");

        assert_eq!(sio.read_status(&clock) & 0x080, 0x080, "the read returns the latched /ACK");
        assert_eq!(sio.peek_status(&clock) & 0x080, 0, "and clears it");
    }

    #[test]
    fn writing_the_next_byte_clears_the_latched_ack() {
        let (mut sio, mut clock, mut irq) = setup();
        sio.write_ctrl(CTRL_DTR | CTRL_TXEN, &mut clock);
        sio.write_tx_data(0x01, &mut clock);
        run(&mut sio, &mut clock, &mut irq);
        assert_eq!(sio.peek_status(&clock) & 0x080, 0x080);

        sio.write_tx_data(0x42, &mut clock);
        assert_eq!(sio.peek_status(&clock) & 0x080, 0, "a stale /ACK must not be seen for the new byte");
    }

    #[test]
    fn ack_is_lost_when_cs_goes_high() {
        let (mut sio, mut clock, mut irq) = setup();
        sio.write_ctrl(CTRL_DTR | CTRL_TXEN | CTRL_DSR_IRQ, &mut clock);
        sio.write_tx_data(0x01, &mut clock);
        run_until(&mut sio, &mut clock, &mut irq, 136 * 8);
        sio.write_ctrl(0, &mut clock); // deselect before /ACK
        run(&mut sio, &mut clock, &mut irq);
        assert_eq!(sio.peek_status(&clock) & 0x280, 0);
    }

    #[test]
    fn transfer_without_device_receives_only_with_rxen() {
        let (mut sio, mut clock, mut irq) = setup();
        sio.write_ctrl(CTRL_TXEN, &mut clock); // /CS high
        sio.write_tx_data(0x01, &mut clock);
        run(&mut sio, &mut clock, &mut irq);
        assert!(rx_fifo(&sio).is_empty());
        assert_ne!(sio.peek_status(&clock) & 0x04, 0, "the transfer still completes");

        sio.write_ctrl(CTRL_TXEN | CTRL_RXEN, &mut clock);
        sio.write_tx_data(0x01, &mut clock);
        run(&mut sio, &mut clock, &mut irq);
        assert_eq!(rx_fifo(&sio), vec![0xFF]);
        assert_eq!(sio.read_ctrl() & CTRL_RXEN, 0, "RXEN is cleared after a byte is received");
        assert!(!sio.ack_asserted);
    }
}
