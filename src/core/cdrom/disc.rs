use crate::core::Resettable;
use crate::core::cdrom::{Region, cue, util};
use crate::core::snapshot::SnapshotAware;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tracing::{debug, error, info, warn};
use zip::ZipArchive;

pub(super) const SECTOR_SIZE : u16 = 2352;

/// Compressed archive formats that can contain a disc image (cue sheet + bin files)
#[derive(Debug,Copy,Clone,PartialEq,Eq)]
pub enum ArchiveType {
    Zip,
    SevenZ,
}

impl ArchiveType {
    /// Detects the archive type from the file extension (case insensitive)
    pub fn from_path(path:&str) -> Option<Self> {
        let upper = path.to_uppercase();
        if upper.ends_with(".ZIP") {
            Some(ArchiveType::Zip)
        }
        else if upper.ends_with(".7Z") {
            Some(ArchiveType::SevenZ)
        }
        else {
            None
        }
    }
}

const FILE_BUFFER_SIZE : usize = 1024 * 1024;

#[derive(Copy,Clone,Debug,Serialize,Deserialize)]
pub struct DiscTime {
    minutes:u8, // 00 - 99
    seconds:u8, // 00 - 59
    frames:u8 // 00 - 74
}

impl DiscTime {
    pub const ZERO_TIME : DiscTime = DiscTime { minutes: 0, seconds: 0, frames: 0 };
    pub const FRAME_TIME : DiscTime = DiscTime { minutes: 0, seconds: 0, frames: 1 };
    pub const _2_SEC_TIME : DiscTime = DiscTime { minutes: 0, seconds: 2, frames: 0 };

    pub fn new(minutes:u8,seconds:u8,frames:u8) -> Self {
        Self { minutes, seconds, frames }
    }

    pub fn new_checked(minutes:u8,seconds:u8,frames:u8) -> Option<Self> {
        if minutes < 80 && seconds < 60 && frames < 75 {
            Some(Self::new(minutes,seconds,frames))
        } else {
            None
        }
    }

    pub fn m(&self) -> u8 {
        self.minutes
    }

    pub fn s(&self) -> u8 {
        self.seconds
    }

    pub fn f(&self) -> u8 {
        self.frames
    }

    pub fn to_lba(&self) -> u32 {
        (self.minutes as u32 * 60 + self.seconds as u32) * 75 + self.frames as u32
    }

    pub fn from_lba(total_frames:u32) -> Self {
        let frames = (total_frames % 75) as u8;
        let total_seconds = total_frames / 75;
        let seconds = (total_seconds % 60) as u8;
        let minutes = (total_seconds / 60) as u8;
        Self { minutes, seconds, frames }
    }

    pub fn from_file_length(file_length:u32) -> Self {
        Self::from_lba(file_length / SECTOR_SIZE as u32)
    }

    pub fn add(&self,other:&Self) -> Self {
        Self::from_lba(self.to_lba() + other.to_lba())
    }

    pub fn sub(&self,other:&Self) -> Self {
        Self::from_lba(self.to_lba().saturating_sub(other.to_lba()))
    }
}

impl fmt::Display for DiscTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}:{:02}", self.minutes, self.seconds,self.frames)
    }
}

impl Into<u32> for DiscTime {
    fn into(self) -> u32 {
        self.to_lba()
    }
}

impl PartialEq for DiscTime {
    fn eq(&self, other: &Self) -> bool {
        self.minutes == other.minutes && self.seconds == other.seconds && self.frames == other.frames
    }
}

impl Eq for DiscTime {}

impl PartialOrd<Self> for DiscTime {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.to_lba().cmp(&other.to_lba()))
    }
}

impl Ord for DiscTime {
    fn cmp(&self, other: &Self) -> Ordering {
        self.to_lba().cmp(&other.to_lba())
    }
}

pub struct BCD {}
impl BCD {
    pub fn decode(value:u8) -> u8 {
        ((value >> 4) * 10) + (value & 0x0F)
    }
    pub fn encode(value:u8) -> u8 {
        ((value / 10) << 4) + (value % 10)
    }
    pub fn is_valid(value:u8) -> bool {
        value <= 0x99
    }
}

#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct AudioLeftRight(pub i16,pub i16);

#[derive(Debug)]
pub enum TrackType {
    Audio,
    Data(u8,u16), // mode, length
}
#[derive(Debug)]
pub enum TrackSectorDataSize {
    DataOnly,
    WholeSectorExceptSyncBytes,
}
#[derive(Debug)]
pub struct DataSector {
    pub track: u8,
    pub sector: [u8; SECTOR_SIZE as usize],
}

impl DataSector {
    fn empty(track:u8) -> Self {
        Self { track, sector: [0; SECTOR_SIZE as usize] }
    }

    /*
    Subheader byte - Submode (SM)
      0   End of Record (EOR) (all Volume Descriptors, and all sectors with EOF)
      1   Video     ;\Sector Type (usually ONE of these bits should be set)
      2   Audio     ; Note: PSX .STR files are declared as Data (not as Video)
      3   Data      ;/
      4   Trigger           (for application use)
      5   Form2             (0=Form1/800h-byte data, 1=Form2, 914h-byte data)
      6   Real Time (RT)
      7   End of File (EOF) (or end of Directory/PathTable/VolumeTerminator)
     */
    pub fn is_audio_adpcm(&self) -> bool {
        let sub_mode = self.sector[18];
        (sub_mode & ((1 << 2) | (1 << 6))) == (1 << 2) | (1 << 6)
    }

    pub fn matches_file_and_channel(&self,file_id:u8,channel_id:u8) -> bool {
        self.sector[16] == file_id && self.sector[17] == channel_id
    }

    /*
    User Data Offset

    Mode	    Offset	Size
    Mode1	    16	    2048
    Mode2 Form1	24	    2048
    Mode2 Form2	24	    2324

    Mode 2:
    Offset  Size  Nome
    0       12    Sync
    12      3     MSF (Minute, Second, Frame)
    15      1     Mode (sempre = 02)
    16      8     Subheader

    Subheader:
    Offset  Size  Nome
    16      1     File Number
    17      1     Channel Number
    18      1     Submode
    19      1     Coding Info
    20      1     File Number (copy)
    21      1     Channel Number (copy)
    22      1     Submode (copy)
    23      1     Coding Info (copy)
     */
    pub fn get_mode2_user_data(&self, data_size:&TrackSectorDataSize) -> &[u8] {
        match data_size {
            TrackSectorDataSize::DataOnly => &self.sector[24..24 + 2048],
            TrackSectorDataSize::WholeSectorExceptSyncBytes => &self.sector[12..]
        }
    }

    pub fn get_audio_data(&self) -> Vec<AudioLeftRight> {
        if self.track == 1 { // data track
            let mut result = Vec::with_capacity(self.sector.len() / 4);
            for i in 0..(self.sector.len() / 4) {
                result.push(AudioLeftRight(0,0));
            }
            return result
        }
        let mut result = Vec::new();
        for i in 0..(self.sector.len() / 4) {
            result.push(AudioLeftRight(i16::from_le_bytes([self.sector[i * 4], self.sector[i * 4 + 1]]),i16::from_le_bytes([self.sector[i * 4 + 2], self.sector[i * 4 + 3]])));
        }
        result
    }

    pub fn get_data_mode(&self) -> u8 {
        self.sector[15]
    }

    pub fn get_data_msf(&self) -> DiscTime {
        DiscTime::new(BCD::decode(self.sector[12]),BCD::decode(self.sector[13]),BCD::decode(self.sector[14]))
    }
}

#[derive(Debug)]
pub struct Track {
    file_id:u8,
    number:u8,
    track_type:TrackType,
    start_time:DiscTime,
    end_time:DiscTime,
    pre_gap: DiscTime,
    post_gap: DiscTime,
    pause_gap: DiscTime,
}

impl Track {
    fn get_file_id(&self) -> u8 {
        self.file_id
    }

    pub fn track_number(&self) -> u8 {
        self.number
    }
    pub fn track_type(&self) -> &TrackType {
        &self.track_type
    }
    pub fn start_time(&self) -> &DiscTime {
        &self.start_time
    }
    pub fn end_time(&self) -> &DiscTime {
        &self.end_time
    }
    pub fn effective_start_time(&self) -> DiscTime {
        self.start_time.add(&self.pre_gap).add(&self.pause_gap)
    }

    fn new(file_id:u8,number:u8,track_type:TrackType,start_time:DiscTime,end_time:DiscTime,pre_gap:DiscTime,post_gap:DiscTime,pause_gap:DiscTime) -> Self {
        Self { file_id, number, track_type, start_time, end_time, pre_gap, post_gap, pause_gap }
    }

    fn read_sector_into(&mut self,file:&mut BufReader<File>, msf:DiscTime, buffer: &mut [u8]) -> std::io::Result<bool> {
        let relative_msf = msf.sub(&self.start_time);
        if relative_msf < self.pre_gap || relative_msf > self.end_time.sub(&self.start_time).sub(&self.post_gap) {
            self.fill_fake_sector(msf, buffer);
            return Ok(true);
        }

        let offset : u64 = relative_msf.sub(&self.pre_gap).to_lba() as u64 * SECTOR_SIZE as u64;
        if let Err(_) = file.seek(SeekFrom::Start(offset)) {
            return Ok(false);
        }
        file.read_exact(buffer)?;

        Ok(true)
    }

    fn fill_fake_sector(&self,msf:DiscTime, buffer: &mut [u8]) {
        info!("Filling fake sector for track {} at time {}",self.track_number(),msf);
        match self.track_type {
            TrackType::Audio => {
                buffer.fill(0);
            }
            TrackType::Data(_,_) => {
                buffer.fill(0);
                //todo!("fill fake data sector");
            }
        }
    }
}

#[derive(Debug)]
pub(super) enum SectorReadResult {
    SectorReadOk(DataSector),
    SectorReadError(std::io::Error),
    EndOfTrack,
    TrackNotFound,
}

#[derive(Debug)]
pub struct Disc {
    original_cue_file_name:String,
    cue_file_name:String,
    tracks:Vec<Track>,
    files:Vec<(BufReader<File>,PathBuf)>,
    region: Option<Region>,
    head_position: DiscTime,
    track_number: u8,
    tracks_start_times: Vec<DiscTime>,
    temp_dir: Option<TempDir>,
}

#[derive(Clone,Serialize, Deserialize)]
pub struct DiscState {
    pub original_cue_file_name:String,
    head_position: DiscTime,
    track_number: u8,
}

impl SnapshotAware for Disc {
    type State = DiscState;

    fn snapshot(&self) -> DiscState {
        DiscState {
            original_cue_file_name:self.original_cue_file_name.clone(),
            head_position:self.head_position,
            track_number:self.track_number,
        }
    }

    fn restore(&mut self, state: DiscState) {
        self.head_position = state.head_position;
        self.track_number = state.track_number;
    }
}

impl Resettable for Disc {
    fn reset_component(&mut self, _hard_reset: bool) {
        self.track_number = 0;
        self.head_position = DiscTime::ZERO_TIME;
        info!("Disc {} reset done",self.cue_file_name);
    }
}

impl Drop for Disc {
    fn drop(&mut self) {
        info!("Closing disc {} ...",self.cue_file_name);
        if let Some(tmp_dir) = self.temp_dir.as_ref() {
            info!("Closing temporary directory {}...",tmp_dir.path().display());
        }
    }
}

impl Disc {
    /// Extracts a zip or 7z archive into a temporary directory and returns it with the path of the first cue sheet found.
    /// The temporary directory is deleted when the returned [`TempDir`] is dropped.
    fn get_cue_path_from_archive(disc_path:&str,archive_type:ArchiveType) -> Result<(TempDir,String),String> {
        let temp_dir = tempfile::tempdir().map_err(|e| format!("cannot create temporary directory: {e}"))?;
        info!("Extracting {:?} archive {} to temporary directory {} ...",archive_type,disc_path,temp_dir.path().display());
        match archive_type {
            ArchiveType::Zip => Self::extract_zip(disc_path,temp_dir.path())?,
            ArchiveType::SevenZ => sevenz_rust2::decompress_file(disc_path,temp_dir.path()).map_err(|e| format!("cannot extract 7z archive: {e:?}"))?,
        }
        match Self::find_cue_file(temp_dir.path()) {
            Some(cue_path) => Ok((temp_dir,cue_path.to_string_lossy().to_string())),
            None => Err("no cue sheet found inside the archive".to_string()),
        }
    }

    fn extract_zip(disc_path:&str,dest:&Path) -> Result<(),String> {
        let file = File::open(disc_path).map_err(|e| format!("cannot open file: {e}"))?;
        let mut archive = ZipArchive::new(file).map_err(|e| format!("invalid zip file: {e}"))?;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| format!("cannot read zip entry #{i}: {e}"))?;
            // enclosed_name rejects absolute paths and '..' components, so no file can be written outside dest
            let Some(relative_path) = entry.enclosed_name() else {
                warn!("Skipping unsafe zip entry '{}'",entry.name());
                continue;
            };
            let path = dest.join(relative_path);
            if entry.is_dir() {
                std::fs::create_dir_all(&path).map_err(|e| format!("cannot create directory {}: {e}",path.display()))?;
                continue;
            }
            // archives may contain files in sub directories without the directory entry
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("cannot create directory {}: {e}",parent.display()))?;
            }
            let mut out = File::create(&path).map_err(|e| format!("cannot create file {}: {e}",path.display()))?;
            info!("Unzipping {} ...",path.display());
            std::io::copy(&mut entry, &mut out).map_err(|e| format!("cannot extract {}: {e}",path.display()))?;
        }
        Ok(())
    }

    /// Searches a cue sheet in `dir`, then in its sub directories.
    fn find_cue_file(dir:&Path) -> Option<PathBuf> {
        let mut sub_dirs = Vec::new();
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                sub_dirs.push(path);
            }
            else if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("cue")) {
                return Some(path);
            }
        }
        sub_dirs.iter().find_map(|sub_dir| Self::find_cue_file(sub_dir))
    }

    pub fn new(cue_file_name:&String) -> Result<Self,String> {
        let (temp_dir,file_name) = match ArchiveType::from_path(cue_file_name) {
            Some(archive_type) => match Self::get_cue_path_from_archive(cue_file_name,archive_type) {
                Ok((tmp_dir,file_name)) => (Some(tmp_dir),file_name),
                Err(e) => {
                    error!("Cannot extract disc from archive '{}': {}",cue_file_name,e);
                    return Err(format!("Failed to extract cue sheet from archive '{}': {}",cue_file_name,e))
                }
            }
            None => (None,cue_file_name.clone()),
        };
        let cue = match cue::parse_cue(file_name.clone()) {
            Ok(cue) => cue,
            Err(e) => return Err(format!("Failed to parse cue sheet '{}': {}",file_name,e))
        };
        let file_path_dir = Path::new(&file_name).parent().unwrap();

        let mut disc = Disc {
            original_cue_file_name: cue_file_name.clone(),
            cue_file_name: file_name.clone(),
            tracks: Vec::new(),
            files: Vec::new(),
            region: None,
            head_position: DiscTime::new(0,0,0),
            track_number: 0,
            tracks_start_times: Vec::new(),
            temp_dir
        };

        let mut absolute_start_time = DiscTime::ZERO_TIME;

        let mut file_id = 0u8;
        for file in cue.files.iter() {
            let bin_path = file_path_dir.join(&file.path);
            if !bin_path.exists() {
                return Err(format!("File '{:?}' referenced in cue sheet '{}' does not exist",file.path,cue_file_name));
            }
            let file_bytes = match File::open(bin_path.clone()) {
                Ok(file) => {
                    let file_len = file.metadata().unwrap().len() as u32;
                    disc.files.push((BufReader::with_capacity(FILE_BUFFER_SIZE,file),bin_path.clone()));
                    file_len
                },
                Err(e) =>
                    return Err(format!("Failed to open file '{}': {}",bin_path.display(),e))
            };

            for i in 0..file.tracks.len() {
                let track = &file.tracks[i];
                let track_type = match track.track_type {
                    cue::TrackType::Audio => TrackType::Audio,
                    cue::TrackType::Mode1_2352  => TrackType::Data(1,SECTOR_SIZE),
                    cue::TrackType::Mode2_2352  => TrackType::Data(2,SECTOR_SIZE),
                    _ => return Err(format!("Unsupported track type {:?}",track.track_type))
                };
                let pregap_len = match track_type {
                    TrackType::Data(_,_) => {
                        // Data tracks always have a 2-second pregap
                        DiscTime::_2_SEC_TIME
                    }
                    TrackType::Audio => {
                        track.pregap.map_or(DiscTime::ZERO_TIME, |pregap| DiscTime::new(pregap.minute,pregap.second,pregap.frame))
                    }
                };
                let track_start = track.indices.iter().find(|i| i.number == 1).map_or(DiscTime::ZERO_TIME,|i| DiscTime::new(i.time.minute,i.time.second,i.time.frame));
                let pause_len = track.indices.iter().find(|i| i.number == 0).map_or(DiscTime::ZERO_TIME, |i| {
                    let pause_start = DiscTime::new(i.time.minute,i.time.second,i.time.frame);
                    track_start.sub(&pause_start)
                });
                let is_last_track_in_file = i == file.tracks.len() - 1;
                let data_end_time = if is_last_track_in_file {
                    DiscTime::from_file_length(file_bytes)
                }
                else {
                    let next_track = &file.tracks[i + 1];
                    let next_pause_start = next_track.indices.iter().find(|i| i.number == 0).map(|i| DiscTime::new(i.time.minute,i.time.second,i.time.frame));
                    let next_start_i = &next_track.indices[1];
                    next_pause_start.unwrap_or(DiscTime::new(next_start_i.time.minute,next_start_i.time.second,next_start_i.time.frame))
                };
                let postgap_len = match track_type {
                    TrackType::Audio => DiscTime::ZERO_TIME,
                    TrackType::Data(_, _) => DiscTime::_2_SEC_TIME,
                };
                let track_len = data_end_time.sub(&track_start);
                let padded_track_len = pregap_len.add(&pause_len).add(&track_len).add(&postgap_len);

                let track = Track::new(
                    file_id,
                    track.number,
                    track_type,
                    absolute_start_time,
                    absolute_start_time.add(&padded_track_len),
                    pregap_len,
                    postgap_len,
                    pause_len,
                );
                disc.tracks.push(track);
                disc.tracks_start_times.push(absolute_start_time);
                absolute_start_time = absolute_start_time.add(&padded_track_len);
            }
            file_id += 1;
        }

        disc.tracks.iter().for_each(|t| info!("  Track [{:?}] {}: {}/{} - {}",t.track_type(),t.track_number(),t.start_time(),t.effective_start_time(),t.end_time()));

        disc.region = util::get_cd_region(&disc.files[0].1).or_else(|| Disc::try_find_region_by_file_name(&disc.cue_file_name));
        Ok(disc)
    }

    fn try_find_region_by_file_name(file_name:&String) -> Option<Region> {
        let name = file_name.to_uppercase();
        if name.contains("(JAPAN)") {
            Some(Region::Japan)
        }
        else if name.contains("(USA)") {
            Some(Region::USA)
        }
        else if name.contains("(EUROPE)") || name.contains("(EU)") {
            Some(Region::Europe)
        }
        else {
            None
        }
    }

    fn find_track(&mut self,msf:DiscTime) -> Option<(&mut Track,&mut BufReader<File>,PathBuf)> {
        let track_index = match self.tracks_start_times.binary_search(&msf) {
            Ok(i) => {
                Some(i)
            },
            Err(i) => {
                if i < self.tracks.len() {
                    Some(i - 1)
                }
                else {
                    let last_track = self.tracks.last().unwrap();
                    if msf <= *last_track.end_time() {
                        Some(self.tracks_start_times.len() - 1)
                    }
                    else {
                        None
                    }
                }
            }
        };
        track_index.map(|i| {
            let track = &mut self.tracks[i];
            let file_id = track.get_file_id() as usize;
            let file_path = self.files[file_id].1.clone();
            let file = &mut self.files[file_id].0;
            (track,file,file_path)
        })
    }

    pub fn get_original_cue_file_name(&self) -> &String {
        &self.original_cue_file_name
    }

    pub fn get_cue_file_name(&self) -> &String {
        &self.cue_file_name
    }

    pub fn get_region(&self) -> Option<Region> {
        self.region
    }

    pub fn force_region(&mut self,region:Region) {
        info!("Forcing region to {:?}",region);
        self.region = Some(region);
    }

    pub fn is_audio_cd(&self) -> bool {
        if let Some(track_1) = self.tracks.get(0) {
            matches!(track_1.track_type,TrackType::Audio)
        } else {
            false
        }
    }

    pub(super) fn read_sector(&mut self) -> SectorReadResult {
        let msf = self.head_position;
        let mut track_number : Option<u8> = None;
        let resp = match self.find_track(msf) {
            Some((track,file,file_path)) => {
                track_number = Some(track.track_number());
                debug!("Reading sector {} from track {} in '{}'",msf,track.track_number(),file_path.display());
                let mut sector = DataSector::empty(track.track_number());
                match track.read_sector_into(file, msf, &mut sector.sector) {
                    Ok(true) => SectorReadResult::SectorReadOk(sector),
                    Ok(false) => SectorReadResult::EndOfTrack,
                    Err(e) => {
                        error!("Failed to read sector {} from track {} in '{}': {}",msf,track.track_number(),file_path.display(),e);
                        SectorReadResult::SectorReadError(e)
                    }
                }
            },
            None => {
                error!("Cannot read sector {}: track not found",msf);
                SectorReadResult::TrackNotFound
            }
        };

        if let Some(tn) = track_number {
            self.track_number = tn - 1;
        }
        resp
    }

    pub fn seek_sector(&mut self,msf:DiscTime) {
        self.head_position = msf;
        match self.find_track(msf) {
            Some((track,..)) => {
                debug!("Seeking to sector {}: found track {}",msf,track.track_number());
                self.track_number = track.track_number() - 1;
            },
            None => {
                error!("Cannot seek to sector {}: track not found",msf);
            }
        }
    }

    pub fn get_head_position(&self) -> DiscTime {
        self.head_position
    }

    pub fn set_next_sector_head_position(&mut self) -> bool {
        self.head_position = self.head_position.add(&DiscTime::FRAME_TIME);
        self.head_position >= self.tracks[self.track_number as usize].end_time
    }
    
    pub fn get_current_track(&self) -> Option<&Track> {
        self.tracks.get(self.track_number as usize)
    }

    pub fn get_tracks(&self) -> &[Track] {
        &self.tracks
    }

    // 0 means last track
    pub fn get_track_by_number(&self,number:u8) -> Option<&Track> {
        if number == 0 {
            return self.tracks.last();
        }
        self.tracks.iter().find(|t| t.track_number() == number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn archive_type_is_detected_from_extension() {
        assert_eq!(ArchiveType::from_path("C:\\games\\game.zip"), Some(ArchiveType::Zip));
        assert_eq!(ArchiveType::from_path("game.ZIP"), Some(ArchiveType::Zip));
        assert_eq!(ArchiveType::from_path("game.7z"), Some(ArchiveType::SevenZ));
        assert_eq!(ArchiveType::from_path("game.7Z"), Some(ArchiveType::SevenZ));
        assert_eq!(ArchiveType::from_path("game.cue"), None);
        assert_eq!(ArchiveType::from_path("game.exe"), None);
    }

    #[test]
    fn zip_with_files_in_sub_directory_without_dir_entry_is_extracted() {
        let work_dir = tempfile::tempdir().unwrap();
        let zip_path = work_dir.path().join("game.zip");
        {
            let mut writer = zip::ZipWriter::new(File::create(&zip_path).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("Game/game.cue", options).unwrap();
            writer.write_all(b"FILE \"game.bin\" BINARY\n").unwrap();
            writer.start_file("Game/game.bin", options).unwrap();
            writer.write_all(&[0u8; 16]).unwrap();
            writer.finish().unwrap();
        }

        let (temp_dir, cue_path) = Disc::get_cue_path_from_archive(zip_path.to_str().unwrap(), ArchiveType::Zip).unwrap();
        assert!(cue_path.to_uppercase().ends_with("GAME.CUE"));
        assert!(temp_dir.path().join("Game").join("game.bin").exists());
    }

    #[test]
    fn archive_without_cue_sheet_is_an_error() {
        let work_dir = tempfile::tempdir().unwrap();
        let zip_path = work_dir.path().join("nocue.zip");
        {
            let mut writer = zip::ZipWriter::new(File::create(&zip_path).unwrap());
            writer.start_file("readme.txt", zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(b"hello").unwrap();
            writer.finish().unwrap();
        }
        assert!(Disc::get_cue_path_from_archive(zip_path.to_str().unwrap(), ArchiveType::Zip).is_err());
    }

    /// Needs a real 7z archive containing a cue sheet: set RPS1_7Z_TEST to its path and run with --ignored
    #[test]
    #[ignore]
    fn real_7z_archive_is_extracted() {
        let path = std::env::var("RPS1_7Z_TEST").expect("RPS1_7Z_TEST not set");
        let (_temp_dir, cue_path) = Disc::get_cue_path_from_archive(&path, ArchiveType::SevenZ).unwrap();
        assert!(Path::new(&cue_path).exists());
        assert!(Path::new(&cue_path).with_file_name("game.bin").exists());
    }

    #[test]
    fn invalid_archive_is_an_error_not_a_panic() {
        let work_dir = tempfile::tempdir().unwrap();
        let bad_path = work_dir.path().join("bad.7z");
        std::fs::write(&bad_path, b"not an archive").unwrap();
        assert!(Disc::get_cue_path_from_archive(bad_path.to_str().unwrap(), ArchiveType::SevenZ).is_err());
        assert!(Disc::get_cue_path_from_archive(bad_path.to_str().unwrap(), ArchiveType::Zip).is_err());
    }
}
