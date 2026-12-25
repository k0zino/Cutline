//! Chinese speech editing contracts.
//!
//! T29-A provides the pure `cutline.speech.v1` Edit IR parser and semantic
//! validator. T29-B adds the pure compile/record layer that maps validated
//! semantic requests to existing range/overlay operations, seam/join records,
//! timeline projections and an in-memory request_id ledger. It does not read a
//! project implicitly and does not touch project persistence/API/Pi flows; the
//! legacy manual edit interface stays unchanged.

pub mod compile;
pub mod edit_ir;

pub use compile::{
    CompiledCoverSpeech, CompiledRemoveWords, CompiledSpeechPlan, SPEECH_COMPILE_SCHEMA_V1,
    SpeechClipProjection, SpeechClipSegment, SpeechClipTiming, SpeechCompileInput,
    SpeechCompileLedger, SpeechCompileOutcome, SpeechFrameRange, SpeechInsertedSegment,
    SpeechJoinRecord, SpeechJoinTiming, SpeechNewSeam, SpeechSeamReason, SpeechSeamRecord,
    SpeechSentenceTiming, SpeechShotTiming, SpeechSourceTimelineMap, SpeechSpanMap,
    SpeechTimelineProjection, SpeechTimingSnapshot, SpeechWordTiming, compile_speech_request,
    compile_speech_request_value,
};
pub use edit_ir::{
    RestorePauseAmount, SPEECH_EDIT_SCHEMA_V1, SpeechClip, SpeechEdit, SpeechEditError,
    SpeechEditErrorCode, SpeechEditRequest, SpeechJoin, SpeechJoinState, SpeechSentence,
    SpeechShot, SpeechSnapshot, SpeechWord, parse_speech_request_json,
    parse_speech_request_value, validate_speech_request, validate_speech_request_value,
};

// T13-A: pure natural-mode edit candidate generation (no execution/API/Pi).
pub mod candidates;

pub use candidates::{
    SPEECH_CANDIDATES_SCHEMA_V1, SpeechCandidateAction, SpeechCandidateDecision,
    SpeechCandidateError, SpeechCandidateErrorCode, SpeechCandidateInput, SpeechCandidateKind,
    SpeechCandidateReport, SpeechCandidateSummary, SpeechCandidateWord, SpeechConfidence,
    SpeechConfidenceLevel, SpeechEvidence, SpeechPauseWindow, SpeechProtectedRange,
    SpeechProtection, SpeechProtectionReason, SpeechReasonCode, SpeechRecordingDemoRange,
    SpeechRhythmMode, SpeechSafeWindow, SpeechWordRole, WordActionCandidate,
    generate_speech_candidates,
};

// T13-B: pure three-strategy rhythm planning overlay (no execution/API/Pi/Store).
pub mod rhythm;

pub use rhythm::{
    SPEECH_RHYTHM_SCHEMA_V1, SpeechAnchorKind, SpeechAnchorProjection, SpeechPauseContext,
    SpeechPauseContextKind, SpeechRhythmClipSummary, SpeechRhythmDecision,
    SpeechRhythmDecisionKind, SpeechRhythmError, SpeechRhythmErrorCode, SpeechRhythmInput,
    SpeechRhythmPlan, SpeechRhythmPolicy, SpeechRhythmReasonCode, SpeechRhythmSeamProjection,
    SpeechRhythmSummary, SpeechSpeakerProfile, SpeechTimelineAnchor, generate_speech_rhythm_plan,
};
