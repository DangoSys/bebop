use super::{accelerator::with_accelerator, design::BallInstance, types::BallDomainConfig};

impl BallDomainConfig {
    pub(super) fn new(balls: Vec<BallInstance>) -> Self {
        let mut instructions = [None; 128];
        for (b, ball) in balls.iter().enumerate() {
            for (i, instruction) in ball.instructions.iter().enumerate() {
                instructions[instruction.funct7 as usize].get_or_insert((b, i));
            }
        }
        Self { balls, instructions }
    }

    fn lookup(&self, funct: u32) -> Option<(&BallInstance, usize)> {
        let (ball, instruction) = (*self.instructions.get(funct as usize)?)?;
        Some((&self.balls[ball], instruction))
    }
}

pub fn instance_for_funct(funct: u32) -> Option<u32> {
    with_accelerator(|p| p.ball_domain.lookup(funct).map(|(ball, _)| ball.id))
}

pub fn ball_class_for_funct(funct: u32) -> Option<&'static str> {
    with_accelerator(|p| p.ball_domain.lookup(funct).map(|(ball, _)| ball.rtl_class.as_str()))
}

pub fn mnemonic_for_funct(funct: u32) -> Option<&'static str> {
    with_accelerator(|p| {
        p.ball_domain
            .lookup(funct)
            .map(|(ball, i)| ball.instructions[i].mnemonic.as_str())
    })
}

pub fn parameters<P: prost::Message + Default>(component: &str, instance: u32) -> P {
    with_accelerator(|topology| {
        let ball = topology
            .ball_domain
            .balls
            .iter()
            .find(|ball| ball.id == instance)
            .unwrap_or_else(|| panic!("missing Ball instance {instance}"));
        let parameter = ball.parameters.as_ref().expect("Ball parameters");
        let component_name = parameter
            .type_url
            .strip_prefix("type.googleapis.com/buckyball.balls.")
            .and_then(|name| name.strip_suffix(".Params"));
        assert_eq!(
            component_name,
            Some(component),
            "wrong parameter schema for Ball instance {instance}"
        );
        P::decode(parameter.value.as_slice()).expect("decode typed Ball parameters")
    })
}
