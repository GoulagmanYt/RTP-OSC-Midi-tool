use crate::packets::midi_packets::midi_event::MidiEvent;

use super::midi_command_list_header::MidiCommandListHeader;

#[derive(Debug)]
pub(crate) struct MidiCommandIterator<'a> {
    data: &'a [u8],
    running_status: Option<u8>,
    read_delta_time: bool,
    partial: Option<PartialCommand>,
    sysex_partial: Option<PartialSysEx>,
}

#[derive(Debug)]
struct PartialCommand {
    status: u8,
    data: [u8; 2],
    used: usize,
    required: usize,
    delta: u32,
}

#[derive(Debug)]
struct PartialSysEx {
    head: u8,
    delta: u32,
    has_data: bool,
}

fn realtime_message(byte: u8) -> Option<midi_types::MidiMessage> {
    use midi_types::MidiMessage;
    match byte {
        0xF8 => Some(MidiMessage::TimingClock),
        0xFA => Some(MidiMessage::Start),
        0xFB => Some(MidiMessage::Continue),
        0xFC => Some(MidiMessage::Stop),
        0xFE => Some(MidiMessage::ActiveSensing),
        0xFF => Some(MidiMessage::Reset),
        _ => None,
    }
}

impl<'a> MidiCommandIterator<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        let command_list_header = MidiCommandListHeader::from_slice(data);
        let read_delta_time = command_list_header.flags().z_flag();
        let offset = command_list_header.size();
        let length = command_list_header.length();
        let slice = &data[offset..length + offset];
        MidiCommandIterator {
            data: slice,
            running_status: None,
            read_delta_time,
            partial: None,
            sysex_partial: None,
        }
    }

    fn next_sysex_event(&mut self, mut sysex: PartialSysEx) -> std::io::Result<MidiEvent<'a>> {
        let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
        let end = self
            .data
            .iter()
            .position(|&b| b >= 0x80)
            .ok_or_else(invalid)?;
        let chunk = &self.data[..end];
        let tail = self.data[end];
        if tail >= 0xF8 {
            let msg = realtime_message(tail).ok_or_else(invalid)?;
            if chunk.is_empty() {
                self.data = &self.data[end + 1..];
                let delta = std::mem::take(&mut sysex.delta);
                self.sysex_partial = Some(sysex);
                return Ok(MidiEvent::new(
                    Some(delta),
                    super::rtp_midi_message::RtpMidiMessage::MidiMessage(msg),
                ));
            }
            self.data = &self.data[end..];
            let delta = std::mem::take(&mut sysex.delta);
            self.sysex_partial = Some(PartialSysEx {
                head: 0xF7,
                delta: 0,
                has_data: true,
            });
            return Ok(MidiEvent::new(
                Some(delta),
                super::rtp_midi_message::RtpMidiMessage::SysExSegment {
                    head: sysex.head,
                    data: chunk,
                    tail: 0xF0,
                },
            ));
        }

        let valid = match (sysex.head, tail) {
            (0xF0 | 0xF7, 0xF0) => !chunk.is_empty() || sysex.has_data,
            (0xF0 | 0xF7, 0xF5 | 0xF7) => true,
            (0xF7, 0xF4) => chunk.is_empty(),
            _ => false,
        };
        if !valid {
            return Err(invalid());
        }
        self.data = &self.data[end + 1..];
        let command = if sysex.head == 0xF0 && matches!(tail, 0xF5 | 0xF7) {
            super::rtp_midi_message::RtpMidiMessage::SysEx(chunk)
        } else {
            super::rtp_midi_message::RtpMidiMessage::SysExSegment {
                head: sysex.head,
                data: chunk,
                tail,
            }
        };
        Ok(MidiEvent::new(Some(sysex.delta), command))
    }

    pub fn try_next(&mut self) -> std::io::Result<Option<MidiEvent<'a>>> {
        use super::{midi_message_ext::ReadWriteExt, rtp_midi_message::RtpMidiMessage};
        use midi_types::MidiMessage;
        let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
        if let Some(sysex) = self.sysex_partial.take() {
            return self.next_sysex_event(sysex).map(Some);
        }
        if self.partial.is_none() {
            if self.data.is_empty() {
                return Ok(None);
            }
            let (delta, bytes) = if self.read_delta_time {
                super::delta_time::read_delta_time(self.data)?
            } else {
                (0, self.data)
            };
            self.data = bytes;
            // A trailing delta without a command is valid RTP-MIDI.
            if bytes.is_empty() {
                return Ok(None);
            }
            let explicit = bytes[0] >= 0x80;
            let status = if explicit {
                bytes[0]
            } else {
                self.running_status.ok_or_else(invalid)?
            };
            match status {
                0x80..=0xEF => self.running_status = Some(status),
                0xF0..=0xF7 => self.running_status = None,
                _ => {}
            }
            self.read_delta_time = true;
            if status == 0xF0 || status == 0xF7 {
                self.data = &bytes[1..];
                return self
                    .next_sysex_event(PartialSysEx {
                        head: status,
                        delta,
                        has_data: false,
                    })
                    .map(Some);
            }
            if status >= 0xF6 {
                let (event, remaining) =
                    MidiEvent::from_be_bytes(bytes, false, self.running_status)?;
                self.data = remaining;
                return Ok(Some(MidiEvent::new(Some(delta), event.command().clone())));
            }
            let required = match status {
                0x80..=0xBF | 0xE0..=0xEF | 0xF2 => 2,
                0xC0..=0xDF | 0xF1 | 0xF3 => 1,
                _ => return Err(invalid()),
            };
            self.data = &bytes[usize::from(explicit)..];
            self.partial = Some(PartialCommand {
                status,
                data: [0; 2],
                used: 0,
                required,
                delta,
            });
        }
        let partial = self.partial.as_mut().expect("partial command initialized");
        while partial.used < partial.required {
            let byte = *self.data.first().ok_or_else(invalid)?;
            self.data = &self.data[1..];
            if byte >= 0xF8 {
                let message = realtime_message(byte).ok_or_else(invalid)?;
                let delta = std::mem::take(&mut partial.delta);
                return Ok(Some(MidiEvent::new(
                    Some(delta),
                    RtpMidiMessage::MidiMessage(message),
                )));
            }
            if byte >= 0x80 {
                return Err(invalid());
            }
            partial.data[partial.used] = byte;
            partial.used += 1;
        }
        let partial = self.partial.take().expect("completed MIDI command");
        let (command, _) = MidiMessage::from_status_byte(
            partial.status,
            partial.status & 0x0F,
            &partial.data[..partial.required],
        )?;
        let RtpMidiMessage::MidiMessage(message) = command else {
            return Err(invalid());
        };
        Ok(Some(MidiEvent::new(
            Some(partial.delta),
            RtpMidiMessage::MidiMessage(message),
        )))
    }
}

impl<'a> Iterator for MidiCommandIterator<'a> {
    type Item = MidiEvent<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.try_next() {
            Ok(event) => event,
            Err(_) => {
                self.data = &[];
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use midi_types::{Channel, MidiMessage, Note};

    use crate::packets::midi_packets::rtp_midi_message::RtpMidiMessage;

    use super::*;

    #[test]
    fn sysex_delimiters_are_validated_before_dispatch() {
        for bytes in [
            &[3, 0xF0, 1, 0xF0][..],
            &[3, 0xF7, 2, 0xF0],
            &[2, 0xF7, 0xF7],
            &[2, 0xF7, 0xF4],
            &[3, 0xF7, 3, 0xF5],
        ] {
            assert!(
                MidiCommandIterator::new(bytes)
                    .try_next()
                    .unwrap()
                    .is_some()
            );
        }
        for bytes in [
            &[2, 0xF0, 0xF0][..],
            &[2, 0xF7, 0xF0],
            &[3, 0xF7, 1, 0xF4],
            &[2, 0xF0, 0xF4],
            &[3, 0xF0, 1, 0x90],
        ] {
            assert!(MidiCommandIterator::new(bytes).try_next().is_err());
        }
    }

    #[test]
    fn test_midi_command_iterator() {
        let data = &[
            70, 145, 65, 0, 11, 62, 0, 32, 126, 37, 8, 12, 8, 131, 136, 62, 83, 193, 93, 197, 83,
            144,
        ];
        let iterator = MidiCommandIterator::new(data);
        let events = iterator.collect::<Vec<_>>();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].delta_time(), 0);
        assert_eq!(events[1].delta_time(), 11);

        let RtpMidiMessage::MidiMessage(MidiMessage::NoteOff(channel, key, velocity)) =
            events[0].command()
        else {
            panic!("Unexpected MIDI command")
        };
        assert_eq!(*channel, Channel::from(1));
        assert_eq!(*key, Note::from(65));
        assert_eq!(*velocity, Into::into(0));

        let RtpMidiMessage::MidiMessage(MidiMessage::NoteOff(channel, key, velocity)) =
            events[1].command()
        else {
            panic!("Unexpected MIDI command")
        };
        assert_eq!(*channel, Channel::from(1));
        assert_eq!(*key, Note::from(62));
        assert_eq!(*velocity, Into::into(0));
    }

    #[test]
    fn sysex_allows_interleaved_system_realtime() {
        let data = &[6, 0xF0, 0x7D, 0xF8, 0x01, 0x02, 0xF7];
        let events = MidiCommandIterator::new(data).collect::<Vec<_>>();
        assert_eq!(events.len(), 3);
        assert_eq!(
            events[0].command(),
            &RtpMidiMessage::SysExSegment {
                head: 0xF0,
                data: &[0x7D],
                tail: 0xF0
            }
        );
        assert_eq!(
            events[1].command(),
            &RtpMidiMessage::MidiMessage(MidiMessage::TimingClock)
        );
        assert_eq!(
            events[2].command(),
            &RtpMidiMessage::SysExSegment {
                head: 0xF7,
                data: &[0x01, 0x02],
                tail: 0xF7
            }
        );
    }
}
