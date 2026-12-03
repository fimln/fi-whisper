use candle_core::{Result, Tensor};
use candle_nn::{Linear, Module};

pub(crate) struct LinearW(Linear);

impl LinearW {
    pub fn new(weight: Tensor, bias: Option<Tensor>) -> Self {
        Self(Linear::new(weight, bias))
    }

    pub fn forward(&self, x: &Tensor) -> Result<Tensor> {
        self.0.forward(x)
    }
}
