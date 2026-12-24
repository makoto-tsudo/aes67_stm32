//! Web画面のレベルメーターに使う音量の測定。

use core::fmt::{self, Display, Formatter};

/// 左右それぞれの最大振幅（0〜2^31）
pub fn peak(frames: &[[i32; 2]]) -> [u32; 2] {
    frames.iter().fold([0; 2], |[l, r], f| [l.max(f[0].unsigned_abs()), r.max(f[1].unsigned_abs())])
}

/// 最大振幅を伝えるServer-Sent Eventsの1件。順に、入力の左右と出力の左右。
///
/// dBへの換算は、浮動小数点の関数がそろっているブラウザに任せる。
pub struct Event(pub [u32; 4]);

impl Display for Event {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "data:[{a},{b},{c},{d}]\n\n")
    }
}

#[cfg(test)]
mod tests {
    use std::string::ToString;

    use super::*;

    #[test]
    fn peak_covers_both_signs_and_the_most_negative_value() {
        assert_eq!(peak(&[]), [0, 0]);
        assert_eq!(peak(&[[5, -7], [-9, 3]]), [9, 7]);
        assert_eq!(peak(&[[i32::MIN, i32::MAX]]), [1 << 31, i32::MAX as u32]);
    }

    #[test]
    fn event_is_a_json_array_ended_by_a_blank_line() {
        assert_eq!(Event([0, 1, 2, u32::MAX]).to_string(), "data:[0,1,2,4294967295]\n\n");
    }
}
