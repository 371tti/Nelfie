#[nelfie_sdk::plugin]
mod commands {
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};

    /// 指定した面数のサイコロを振ります。
    #[command(api = "dice/random@1.roll", discoverable, output = "json")]
    fn dice(
        #[arg("面数（既定は6）", min = 2)] sides: Option<i64>
    ) -> Result<String, String> {
        Ok(roll(sides.unwrap_or(6) as u64).to_string())
    }

    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct Roll {
        /// サイコロの個数
        #[schemars(range(min = 1, max = 100))]
        count: u32,
        /// サイコロの面数
        #[schemars(range(min = 2, max = 1000))]
        sides: u32,
    }

    #[derive(Serialize, JsonSchema)]
    struct Rolls {
        rolls: Vec<u64>,
        total: u64,
    }

    /// 同じ面数のサイコロを複数振り、各出目と合計を返します。
    #[provide(path = "dice/random@1.roll-many", discoverable)]
    fn roll_many(_: &nelfie_sdk::Context, input: Roll) -> Result<Rolls, String> {
        let rolls: Vec<_> = (0..input.count).map(|_| roll(input.sides.into())).collect();
        let total = rolls.iter().sum();
        Ok(Rolls { rolls, total })
    }

    fn roll(sides: u64) -> u64 {
        let threshold = sides.wrapping_neg() % sides;
        loop {
            let roll = nelfie_sdk::random_u64();
            if roll >= threshold {
                return roll % sides + 1;
            }
        }
    }
}
