//! The recognition model, shared by every reader, and its class list.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use rten::{ModelOptions, RunOptions, ThreadPool, op_registry};
use rten_tensor::prelude::*;
use rten_tensor::{NdTensor, NdTensorView};

use crate::ctc::BLANK_CHAR;
use crate::tensor::TENSOR_H;
use crate::{Error, MODEL_BYTES};

/// The model's metadata field that lists its alphabet.
const CHARACTER: &str = "character";

/// The process's one loaded model, for as long as a reader holds it. A second one would hold
/// another copy of the graph.
static SHARED: Mutex<Weak<Model>> = Mutex::new(Weak::new());

/// The recognition graph, the options it runs with, and the classes it outputs.
pub(crate) struct Model {
    graph: rten::Model,
    options: RunOptions,
    pub classes: Vec<char>,
    pub index: HashMap<char, usize>,
}

impl Model {
    /// The process's model, loaded to run on `threads` threads if no reader holds it.
    pub fn shared(threads: usize) -> Result<Arc<Model>, Error> {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(model) = shared.upgrade() {
            return Ok(model);
        }
        let model = Arc::new(Model::load(threads)?);
        *shared = Arc::downgrade(&model);
        Ok(model)
    }

    /// Loads the embedded model with only the operators it uses, so the others are not
    /// linked.
    ///
    /// A dry run checks the class count against the model's own output width, so a model
    /// swapped under the pruned one fails at load instead of scoring garbage.
    fn load(threads: usize) -> Result<Model, Error> {
        let graph = ModelOptions::with_ops(op_registry!(
            Add,
            AveragePool,
            BatchNormalization,
            Conv,
            Div,
            Erf,
            HardSigmoid,
            Identity,
            MatMul,
            Mul,
            ReduceMean,
            Relu,
            Softmax,
            Squeeze,
            Transpose,
            Unsqueeze
        ))
        .load_static_slice(MODEL_BYTES)?;
        let (classes, index) = classes(&graph)?;
        let model = Model {
            graph,
            options: RunOptions::default()
                .with_thread_pool(Some(Arc::new(ThreadPool::with_num_threads(threads.max(1))))),
            classes,
            index,
        };
        let (_, _, model_classes) = model.run(1, 64, &vec![0f32; 3 * TENSOR_H * 64])?;
        if model_classes != model.classes.len() {
            return Err(Error::Model(format!(
                "model outputs {model_classes} classes, metadata lists {}",
                model.classes.len()
            )));
        }
        Ok(model)
    }

    /// Runs `n` planar crops of width `w` and returns the softmax output with its timestep
    /// and class counts.
    pub fn run(&self, n: usize, w: usize, data: &[f32]) -> Result<(Vec<f32>, usize, usize), Error> {
        let input = NdTensorView::try_from_data([n, 3, TENSOR_H, w], data)
            .map_err(|e| Error::Tensor(e.to_string()))?;
        let probs: NdTensor<f32, 3> = self
            .graph
            .run_one(input.into(), Some(self.options.clone()))?
            .try_into()
            .map_err(|e: rten::TryFromValueError| Error::Model(e.to_string()))?;
        let [_, t, c] = probs.shape();
        Ok((probs.into_data(), t, c))
    }
}

/// The classes blank, the model's `character` dict in order, then space, plus the
/// character lookup. The pruned model ships only the scoreboard's alphabet (printable
/// ASCII plus the Latin-1 letters), so class index 0 is blank, the dict lines are
/// 1..=n and space is n+1. See `tools/prune_head.py`.
fn classes(graph: &rten::Model) -> Result<(Vec<char>, HashMap<char, usize>), Error> {
    let (_, character) = graph
        .metadata()
        .fields()
        .find(|(name, _)| *name == CHARACTER)
        .ok_or_else(|| Error::Model(format!("model metadata has no '{CHARACTER}' list")))?;
    let mut classes: Vec<char> = vec![BLANK_CHAR];
    let mut index = HashMap::new();
    for line in character.split('\n') {
        let mut chars = line.chars();
        let first = chars.next().unwrap_or(BLANK_CHAR);
        classes.push(first);
        if chars.next().is_none() && first != ' ' {
            index.insert(first, classes.len() - 1);
        }
    }
    // Space is the last class, after the metadata list.
    classes.push(' ');
    index.insert(' ', classes.len() - 1);
    Ok((classes, index))
}
