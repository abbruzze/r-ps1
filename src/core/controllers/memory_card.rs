use crate::core::controllers::MemoryCardCommand;
use crate::core::snapshot::SnapshotAware;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::io::{ErrorKind, Read, Write};
use tracing::{info, warn};

/// Snapshot of the full Controller state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryCardState {
    memory: Vec<u8>,
    present: bool,
    file_name: Option<String>,
    flag: u8,
    sector_number: u16,
    checksum: u8,
    bytes_count: usize,
    modified: bool,
}

#[derive(Debug)]
pub struct MemoryCard {
    memory: Vec<u8>,
    present: bool,
    file_name: Option<String>,
    memory_card_command: MemoryCardCommand,
    flag: u8,
    sector_number: u16,
    checksum: u8,
    bytes_count: usize,
    modified: bool,
}

impl MemoryCard {
    const MEM_SIZE : usize = 128 * 1024;

    pub(super) fn new() -> Self {
        let card = MemoryCard {
            memory: vec![],
            present: false,
            file_name: None,
            memory_card_command: MemoryCardCommand::Read,
            flag: 0x8,
            sector_number: 0,
            checksum: 0,
            bytes_count: 0,
            modified: false,
        };

        card
    }

    pub(super) fn save(&mut self) {
        if self.modified {
            if let Some(file_name) = self.file_name.as_ref() {
                let mut file = File::create(file_name).unwrap();
                match file.write_all(&self.memory) {
                    Ok(_) => {
                        self.modified = false;
                        info!("Memory card snapshot {} saved",file_name)
                    }
                    Err(e) => warn!("Error writing memory card snapshot {}: {}",file_name,e),
                }
            }
        }
    }

    pub(super) fn reset(&mut self) {
        self.flag = 0x8;
        self.bytes_count = 0;
        self.checksum = 0;
    }

    pub(super) fn get_sector_number(&self) -> u16 {
        self.sector_number
    }

    pub(super) fn set_sector_number(&mut self, sector_number: u16) {
        self.sector_number = sector_number;
        self.checksum = ((sector_number >> 8) as u8) ^ (sector_number as u8); // MSB xor LSB
        self.bytes_count = 0;
    }

    /*
    Total Memory 128KB = 131072 bytes = 20000h bytes
      1 Block 8KB = 8192 bytes = 2000h bytes
      1 Frame 128 bytes = 80h bytes
     */
    pub(super) fn read_sector_data(&mut self) -> (u8,bool) {
        if self.bytes_count > 127 {
            return (0xFF,true)
        }
        let byte = self.memory[((self.sector_number as usize) << 7) + self.bytes_count]; // 1 sector = 128 bytes
        self.bytes_count += 1;
        self.checksum ^= byte;
        (byte,self.bytes_count == 128)
    }

    pub(super) fn write_sector_data(&mut self,byte:u8) -> bool {
        if self.bytes_count > 127 {
            return true;
        }
        // FLAG byte
        // Bit3=1 is indicating that the directory wasn't read yet (allowing to sense memory card changes).
        // For some strange reason, bit3 is NOT reset when reading from the card, but rather when writing to it.
        self.flag &= !(1 << 3);
        self.memory[((self.sector_number as usize) << 7) + self.bytes_count] = byte;
        self.bytes_count += 1;
        self.checksum ^= byte;
        self.modified = true;
        self.bytes_count == 128
    }

    pub(super) fn get_checksum(&self) -> u8 {
        self.checksum
    }

    pub(super) const fn get_id(&self) -> u16 {
        0x5A5D
    }

    pub(super) const fn get_command_ack(&self) -> u16 {
        0x5C5D
    }

    pub(super) fn get_flag(&self) -> u8 {
        self.flag
    }

    pub(super) fn set_command(&mut self, command: MemoryCardCommand) {
        self.memory_card_command = command;
    }

    pub(super) fn get_command(&self) -> &MemoryCardCommand {
        &self.memory_card_command
    }

    pub fn set_present(&mut self,present:bool) {
        let size = if present { Self::MEM_SIZE } else { 0 };
        self.memory.resize(size,0);
        self.present = present;
    }

    pub fn is_present(&self) -> bool {
        self.present
    }

    pub fn set_file_name(&mut self,file_name:String) -> io::Result<()> {
        let mut file = File::open(&file_name)?;
        self.memory.clear();
        let n = file.read_to_end(&mut self.memory)?;
        if n != Self::MEM_SIZE {
            warn!("Invalid memory card snapshot {}: expected {} bytes, found {}",file_name,Self::MEM_SIZE,n);
            Err::<(),io::Error>(io::Error::new(ErrorKind::InvalidData,"Invalid memory card snapshot size"))
        }
        else {
            self.present = true;
            self.file_name = Some(file_name.clone());
            info!("Memory card '{file_name}' loaded successfully.");
            Ok(())
        }
    }
}

impl SnapshotAware for MemoryCard {
    type State = MemoryCardState;

    fn snapshot(&self) -> MemoryCardState {
        MemoryCardState {
            memory: self.memory.clone(),
            present: self.present,
            file_name: self.file_name.clone(),
            flag: self.flag,
            sector_number: self.sector_number,
            checksum: self.checksum,
            bytes_count: self.bytes_count,
            modified: self.modified,
        }
    }

    fn restore(&mut self, state: MemoryCardState) {
        self.memory = state.memory;
        self.present = state.present;
        self.file_name = state.file_name;
        self.flag = state.flag;
        self.sector_number = state.sector_number;
        self.checksum = state.checksum;
        self.bytes_count = state.bytes_count;
        self.modified = state.modified;
    }
}