//! One request to a model: choosing it, setting its cost aside, sending and repeating.

use crate::{
    CancellationToken, Config, EventKind, Ledger, Limits, Outcome, Reservation,
    event::Emitter,
    ledger::cost,
    recording::{resolution, unrecorded},
};
use harness_ai::{
    Capability, Completion, Content, Message, ModelId, Provider, ProviderError, Request,
    StopReason, ToolSpec, Usage,
};
use harness_route::{Ask, Need, Refusal, Router};
use harness_trace::{Happened, Tracer};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep, sleep_until},
};

/// The longest wait a provider can ask for before the run gives up instead.
const LONGEST_WAIT: Duration = Duration::from_secs(300);

/// What it takes to reach a model.
#[derive(Clone)]
pub struct Client {
    router: Arc<Router>,
    providers: Vec<Arc<dyn Provider>>,
    ledger: Arc<Ledger>,
    limits: Limits,
}

/// What to ask.
pub struct Job<'a> {
    /// Who may answer. The requirements that follow from the content are added.
    pub ask: Ask,
    pub system: Option<&'a str>,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    /// Size of all of it.
    pub tokens: u64,
    pub max_output_tokens: u32,
    /// Whether the caller can shorten the conversation. If only its length is in the way, the
    /// outcome is then [`Outcome::ContextOverflow`] rather than a refusal.
    pub can_shorten: bool,
    pub tracer: &'a Tracer,
}

/// What came back.
pub struct Answer {
    pub model: ModelId,
    pub completion: Completion,
    /// Size of the conversation including the answer, if the provider counted it.
    pub tokens: Option<u64>,
}

impl Client {
    pub fn new(config: &Config) -> Self {
        Self {
            router: Arc::clone(&config.router),
            providers: config.providers.clone(),
            ledger: Arc::clone(&config.ledger),
            limits: config.limits,
        }
    }

    /// The context window of a model.
    pub fn window(&self, model: &ModelId) -> Option<u32> {
        let mut models = self.providers.iter().flat_map(|provider| provider.models());
        let model = models.find(|known| known.id == *model);
        model.map(|known| known.context_window)
    }

    pub async fn ask(
        &self,
        job: Job<'_>,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<Answer, Outcome> {
        let worst = Usage {
            input: job.tokens,
            output: job.max_output_tokens.into(),
            ..Usage::default()
        };
        let models = || {
            let providers = self.providers.iter();
            providers.flat_map(|p| p.models().iter().map(move |m| (p, m)))
        };
        let spent = models()
            .filter(|(_, model)| self.ledger.is_spent(&model.id, cost(model, &worst)))
            .map(|(_, model)| model.id.clone())
            .collect();
        let length = Need::Context(u32::try_from(worst.input + worst.output).unwrap_or(u32::MAX));
        let mut ask = Ask {
            require: job.needs(length),
            spent,
            ..job.ask
        };
        let decision = self.router.resolve(&ask);
        job.tracer.resolved(|| resolution(&decision));
        out.emit(EventKind::ModelResolved(Box::new(decision.clone())))
            .await;
        let chosen = match decision.outcome {
            Ok(choice) => choice.model,
            Err(refusal) => {
                // If only the length is in the way, a shorter conversation may still fit.
                ask.require.retain(|need| *need != length);
                let too_long = job.can_shorten
                    && matches!(refusal, Refusal::Unmet { .. })
                    && self.router.resolve(&ask).outcome.is_ok();
                return Err(if too_long {
                    Outcome::ContextOverflow
                } else {
                    Outcome::Refused(refusal)
                });
            }
        };
        let Some((provider, model)) = models().find(|(_, model)| model.id == chosen) else {
            let reason = format!("no provider is set up for {chosen}");
            return Err(Outcome::Failed { reason });
        };
        let request = Request {
            model: chosen.clone(),
            system: job.system.map(Into::into),
            messages: job.messages.to_vec(),
            tools: job.tools.to_vec(),
            max_output_tokens: job.max_output_tokens,
        };
        let recorded = job.tracer.requested(&request);
        recorded.map_err(|error| unrecorded(&error))?;
        let mut reservation = self
            .ledger
            .reserve(&chosen, &decision.stage, cost(model, &worst))
            .map_err(|limit| Outcome::BudgetSpent { limit })?;
        let sent = self
            .send(
                &**provider,
                &request,
                &mut reservation,
                cancel,
                job.tracer,
                out,
            )
            .await?;
        let Some(completion) = sent else {
            reservation.settle_in_full();
            return Err(Outcome::Cancelled);
        };
        let written = estimate(&completion.content);
        let mut usage = completion.usage.unwrap_or(Usage {
            input: job.tokens,
            output: written,
            ..Usage::default()
        });
        let mut tokens = None;
        if completion.stop_reason == StopReason::Aborted {
            // It was still paid for, and the provider's count may stop short of the end.
            usage.output = usage.output.max(written);
        } else {
            let sum = |u: Usage| u.input + u.output + u.cache_read + u.cache_write;
            tokens = completion.usage.map(sum).filter(|sum| *sum > 0);
        }
        let usd = cost(model, &usage);
        reservation.settle(usd);
        job.tracer.answered(&completion, usd);
        Ok(Answer {
            model: chosen,
            completion,
            tokens,
        })
    }

    /// Sends a request, repeating it while the provider is busy. `None` means that the run was
    /// cancelled and the provider did not stop in time.
    async fn send(
        &self,
        provider: &dyn Provider,
        request: &Request,
        reservation: &mut Reservation,
        cancel: &CancellationToken,
        tracer: &Tracer,
        out: &mut Emitter,
    ) -> Result<Option<Completion>, Outcome> {
        let mut attempt = 0;
        loop {
            if cancel.is_cancelled() {
                return Err(Outcome::Cancelled);
            }
            let model = request.model.clone();
            out.emit(EventKind::Requested { model }).await;
            reservation.under_way(true);
            let grace = self.limits.grace;
            let answered = stream(provider, request, cancel, grace, tracer, out).await;
            let error = match answered {
                None => return Ok(None),
                Some(Ok(completion)) => return Ok(Some(completion)),
                Some(Err(error)) => error,
            };
            // Without a reply it is unknown what the provider will charge.
            reservation.under_way(matches!(error, ProviderError::NoReply(_)));
            if matches!(error, ProviderError::ContextOverflow(_)) {
                tracer.happened(|| Happened::Overflow);
                return Err(Outcome::ContextOverflow);
            }
            let backoff = Duration::from_secs(1 << attempt.min(6));
            let wait = match &error {
                ProviderError::RateLimited { retry_after, .. } => retry_after.unwrap_or(backoff),
                ProviderError::Unreachable(_) => backoff,
                _ => Duration::MAX,
            };
            let reason = error.to_string();
            if attempt == self.limits.retries || wait > LONGEST_WAIT {
                return Err(Outcome::Failed { reason });
            }
            attempt += 1;
            tracer.error(&reason);
            let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
            tracer.happened(|| Happened::Retry { wait_ms });
            out.emit(EventKind::Retrying { wait, reason }).await;
            tokio::select! {
                () = sleep(wait) => {}
                () = cancel.cancelled() => return Err(Outcome::Cancelled),
            }
        }
    }
}

impl Job<'_> {
    /// What the conversation demands of a model, whatever the policy adds.
    fn needs(&self, length: Need) -> Vec<Need> {
        let mut content = self.messages.iter().flat_map(|message| &message.content);
        let images = content.any(|content| matches!(content, Content::Image { .. }));
        [
            (!self.tools.is_empty()).then_some(Need::Capability(Capability::Tools)),
            images.then_some(Need::Capability(Capability::Vision)),
            Some(length),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// Passes on one answer's events. On cancellation the provider is told by closing the channel, so
/// it can return what it has; `None` means it did not within the grace period.
async fn stream(
    provider: &dyn Provider,
    request: &Request,
    cancel: &CancellationToken,
    grace: Duration,
    tracer: &Tracer,
    out: &mut Emitter,
) -> Option<Result<Completion, ProviderError>> {
    let (sender, mut events) = mpsc::channel(64);
    let mut answer = provider.stream(request, sender);
    let mut deadline = None;
    let answer = loop {
        tokio::select! {
            biased;
            () = cancel.cancelled(), if deadline.is_none() => {
                events.close();
                deadline = Some(Instant::now() + grace);
            }
            Some(event) = events.recv() => {
                tracer.first_token();
                out.emit(EventKind::Model(event)).await;
            }
            answer = &mut answer => break Some(answer),
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                break None;
            }
        }
    };
    while let Ok(event) = events.try_recv() {
        tracer.first_token();
        out.emit(EventKind::Model(event)).await;
    }
    answer
}

/// Bytes per token, times two. Current models average about 2.5 bytes of English per token, and
/// too high a count is safer than too low a one.
const HALF_BYTES_PER_TOKEN: usize = 5;

/// A rough token count, for what no provider has counted yet.
pub fn estimate(content: &[Content]) -> u64 {
    let bytes = content.iter().map(|content| match content {
        Content::Text { text } => text.len(),
        // Providers scale images down, so their size in bytes says little.
        Content::Image { .. } => 8000,
        Content::Reasoning { text, opaque } => text
            .len()
            .max(opaque.as_ref().map_or(0, |opaque| opaque.data.len())),
        Content::ToolCall {
            name, arguments, ..
        } => name.len() + arguments.to_string().len(),
        Content::ToolResult { output, .. } => output.len(),
    });
    tokens(bytes.sum())
}

pub fn estimate_all(messages: &[Message]) -> u64 {
    let sizes = messages.iter().map(|message| estimate(&message.content));
    sizes.sum()
}

pub fn tokens(bytes: usize) -> u64 {
    (bytes * 2).div_ceil(HALF_BYTES_PER_TOKEN) as u64
}
