//! 仅由两个实例插件编入；Struct 传来的整数也可能是浮点表示。
use serde::{Deserialize, Deserializer, de::Error};
use serde_json::{Value, json};

pub fn schema(max: u16) -> Value {
    json!({"type":"array","uniqueItems":true,"items":{"type":"integer","minimum":0,"maximum":max},
        "description":"逻辑 CPU 编号；仅普通进程和 Docker 支持。编辑省略保留，空数组解除，下次启动生效。"})
}

pub fn decode<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Vec<u16>>, D::Error> {
    let mut cores = Vec::new();
    for number in Vec::<f64>::deserialize(de)? {
        if number.fract() != 0.0 || !(0.0..=f64::from(u16::MAX)).contains(&number) {
            return Err(D::Error::custom("CPU 编号须为 0 至 65535 的整数"));
        }
        cores.push(number as u16);
    }
    cores.sort_unstable();
    if cores.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(D::Error::custom("CPU 编号不能重复"));
    }
    Ok(Some(cores))
}

#[cfg(test)]
#[test]
fn cpu_cores_distinguish_zero_clear_and_invalid_struct_values() {
    assert_eq!(decode(json!([4.0, 0, 2])).unwrap(), Some(vec![0, 2, 4]));
    assert_eq!(decode(json!([])).unwrap(), Some(vec![]));
    for bad in [
        json!(null),
        json!("0 2"),
        json!(["1"]),
        json!([2, 0, 2.0]),
        json!([-1]),
        json!([65536]),
        json!([1.0000000000000002]),
    ] {
        assert!(decode(bad).is_err());
    }
}
