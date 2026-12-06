use super::{Event, MAX_STREAM_PAYLOAD, READ_BUDGET, invalid, proto, unexpected};
use gsm_plugin_sdk::StreamError;
use gsm_pty_runtime::{ExitInfo, OutputChunk};
use prost::Message;
use std::vec::IntoIter;

pub(super) struct Batch {
    gap: Option<u64>,
    chunks: IntoIter<OutputChunk>,
    exited: Option<ExitInfo>,
    last_seq: u64,
}

impl Batch {
    pub(super) fn window(
        cursor: u64,
        first: u64,
        next: u64,
        gap: bool,
    ) -> Result<Self, StreamError> {
        if first == 0 || first > next || gap != (cursor.saturating_add(1) < first) {
            return Err(unexpected("核对输出可用序号范围"));
        }
        if cursor >= next {
            return Err(invalid("输出续读游标超出该运行已产生的序号"));
        }
        Ok(Self {
            gap: gap.then_some(first),
            chunks: Vec::new().into_iter(),
            exited: None,
            last_seq: next - 1,
        })
    }

    pub(super) fn new(
        cursor: u64,
        first: u64,
        next: u64,
        gap: bool,
        chunks: Vec<OutputChunk>,
        exited: Option<ExitInfo>,
    ) -> Result<Self, StreamError> {
        let mut batch = Self::window(cursor, first, next, gap)?;
        let start = if gap { first - 1 } else { cursor };
        let mut last = start;
        let mut bytes = 0usize;
        for chunk in &chunks {
            bytes = bytes.saturating_add(chunk.bytes.len());
            if chunk.seq != last + 1
                || chunk.seq >= next
                || chunk.bytes.is_empty()
                || bytes > READ_BUDGET
                || chunk.bytes.len() + 24 > MAX_STREAM_PAYLOAD
            {
                return Err(unexpected("核对输出批次连续性和大小"));
            }
            last = chunk.seq;
        }
        if last == start && last < batch.last_seq {
            return Err(unexpected("读取 Runner 有效输出"));
        }
        batch.chunks = chunks.into_iter();
        // 结束事件只能排在该进程全部可用输出之后；分页未读完不得提前结束流。
        batch.exited = if last == batch.last_seq { exited } else { None };
        Ok(batch)
    }

    pub(super) fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub(super) fn next(&mut self) -> Option<(Event, Option<u64>)> {
        if let Some(first) = self.gap.take() {
            return Some((
                Event::Gap(proto::HistoryGap {
                    first_available_seq: first,
                }),
                Some(first - 1),
            ));
        }
        if let Some(chunk) = self.chunks.next() {
            let frame = proto::Output {
                seq: chunk.seq,
                data: chunk.bytes,
            };
            debug_assert!(frame.encoded_len() + 5 <= MAX_STREAM_PAYLOAD);
            return Some((Event::Output(frame), Some(chunk.seq)));
        }
        self.exited.take().map(|exit| {
            (
                Event::Exited(proto::RunExit {
                    exit_code: exit.code,
                }),
                None,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(seq: u64) -> OutputChunk {
        OutputChunk {
            seq,
            bytes: vec![8, 10, 255],
        }
    }
    fn exit() -> ExitInfo {
        ExitInfo {
            code: Some(19),
            signal: None,
            stopped: false,
        }
    }

    #[test]
    fn gap_precedes_outputs_and_exit_waits_for_replay_tail() {
        let mut first = Batch::new(1, 4, 7, true, vec![chunk(4), chunk(5)], Some(exit())).unwrap();
        assert!(matches!(
            first.next(),
            Some((
                Event::Gap(proto::HistoryGap {
                    first_available_seq: 4
                }),
                Some(3)
            ))
        ));
        assert!(matches!(
            first.next(),
            Some((Event::Output(proto::Output { seq: 4, .. }), Some(4)))
        ));
        assert!(matches!(
            first.next(),
            Some((Event::Output(proto::Output { seq: 5, .. }), Some(5)))
        ));
        assert!(first.next().is_none());
        let mut tail = Batch::new(5, 4, 7, false, vec![chunk(6)], Some(exit())).unwrap();
        assert!(matches!(
            tail.next(),
            Some((Event::Output(proto::Output { seq: 6, .. }), Some(6)))
        ));
        assert!(matches!(
            tail.next(),
            Some((
                Event::Exited(proto::RunExit {
                    exit_code: Some(19)
                }),
                None
            ))
        ));
    }

    #[test]
    fn wrong_gap_duplicate_output_and_future_cursor_are_rejected() {
        assert!(Batch::new(1, 4, 7, false, vec![chunk(4)], None).is_err());
        assert!(Batch::new(3, 4, 7, false, vec![chunk(4), chunk(4)], None).is_err());
        assert!(Batch::window(7, 4, 7, false).is_err());
        assert!(Batch::new(6, 4, 7, false, vec![], Some(exit())).is_ok());
    }
}
