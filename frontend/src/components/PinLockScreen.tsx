import { useCallback, useEffect, useRef, useState } from 'react';
import { Delete, Loader2, Lock } from 'lucide-react';
import { authenticateRemotePin, RemoteAuthError } from '../api/remote';

export interface PinLockScreenProps {
  onUnlocked: () => void;
  initialRetryAfterSecs?: number;
}

const MAX_PIN_LENGTH = 12;
const KEYPAD_DIGITS = ['1', '2', '3', '4', '5', '6', '7', '8', '9'] as const;

export function PinLockScreen({
  onUnlocked,
  initialRetryAfterSecs = 0,
}: PinLockScreenProps) {
  const [pin, setPin] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [cooldownSecs, setCooldownSecs] = useState<number>(() =>
    Math.max(0, Math.ceil(initialRetryAfterSecs)),
  );
  const [prevInitialRetry, setPrevInitialRetry] = useState(initialRetryAfterSecs);
  const inputRef = useRef<HTMLInputElement>(null);

  if (initialRetryAfterSecs !== prevInitialRetry) {
    setPrevInitialRetry(initialRetryAfterSecs);
    if (initialRetryAfterSecs > 0) {
      setCooldownSecs(Math.ceil(initialRetryAfterSecs));
    }
  }

  useEffect(() => {
    if (cooldownSecs <= 0) return;
    const timer = window.setInterval(() => {
      setCooldownSecs((prev) => (prev <= 1 ? 0 : prev - 1));
    }, 1000);
    return () => window.clearInterval(timer);
  }, [cooldownSecs]);

  const isLockedOut = cooldownSecs > 0;

  const submitPin = useCallback(
    async (valueToSubmit?: string) => {
      const candidate = (valueToSubmit ?? pin).trim();
      if (!candidate || submitting || cooldownSecs > 0) return;

      setSubmitting(true);
      setErrorMsg(null);
      try {
        const result = await authenticateRemotePin(candidate);
        if (result.authenticated) {
          setPin('');
          onUnlocked();
        } else {
          setErrorMsg('Authentication failed.');
        }
      } catch (err: unknown) {
        if (err instanceof RemoteAuthError) {
          if (err.status === 429) {
            const retrySecs = Math.max(1, Math.ceil(err.retry_after_secs ?? 30));
            setCooldownSecs(retrySecs);
            setPin('');
            setErrorMsg(null);
          } else if (err.status === 401) {
            setPin('');
            if (typeof err.remaining_attempts === 'number') {
              const unit = err.remaining_attempts === 1 ? 'attempt' : 'attempts';
              setErrorMsg(`Incorrect PIN · ${err.remaining_attempts} ${unit} left`);
            } else {
              setErrorMsg(err.message || 'Incorrect PIN');
            }
          } else {
            setErrorMsg(err.message || 'Authentication failed.');
          }
        } else {
          setErrorMsg(err instanceof Error ? err.message : 'Authentication failed.');
        }
      } finally {
        setSubmitting(false);
      }
    },
    [cooldownSecs, onUnlocked, pin, submitting],
  );

  const appendDigit = (digit: string) => {
    if (submitting || isLockedOut) return;
    setErrorMsg(null);
    setPin((prev) => (prev.length >= MAX_PIN_LENGTH ? prev : prev + digit));
  };

  const handleBackspace = () => {
    if (submitting || isLockedOut) return;
    setErrorMsg(null);
    setPin((prev) => prev.slice(0, -1));
  };

  const handleClear = () => {
    if (submitting || isLockedOut) return;
    setErrorMsg(null);
    setPin('');
  };

  return (
    <div className="pin-lock-screen" role="main" aria-label="Remote PIN lock">
      <div className="pin-lock-card">
        <div className="pin-lock-icon-wrap" aria-hidden="true">
          <Lock size={24} />
        </div>
        <h1 className="pin-lock-title">Harness2000 Remote</h1>
        <p className="pin-lock-subtitle">Enter PIN to unlock</p>

        <form
          className="pin-lock-form"
          onSubmit={(e) => {
            e.preventDefault();
            void submitPin();
          }}
        >
          <div className="pin-lock-input-wrap">
            <input
              ref={inputRef}
              type="password"
              inputMode="numeric"
              autoComplete="current-password"
              maxLength={MAX_PIN_LENGTH}
              className="form-input pin-lock-input"
              placeholder="PIN"
              aria-label="Remote access PIN"
              value={pin}
              disabled={submitting || isLockedOut}
              onChange={(e) => {
                setErrorMsg(null);
                setPin(e.target.value.slice(0, MAX_PIN_LENGTH));
              }}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault();
                  void submitPin();
                } else if (e.key === 'Escape') {
                  handleClear();
                }
              }}
            />
          </div>

          <div className="pin-lock-feedback" role="status" aria-live="polite">
            {isLockedOut ? (
              <span className="pin-lock-error">
                Too many attempts · Try again in {cooldownSecs}s
              </span>
            ) : errorMsg ? (
              <span className="pin-lock-error">{errorMsg}</span>
            ) : null}
          </div>

          <div className="pin-lock-keypad" role="group" aria-label="PIN keypad">
            {KEYPAD_DIGITS.map((digit) => (
              <button
                key={digit}
                type="button"
                className="pin-lock-key"
                disabled={submitting || isLockedOut}
                onClick={() => appendDigit(digit)}
              >
                {digit}
              </button>
            ))}
            <button
              type="button"
              className="pin-lock-key pin-lock-key-action"
              disabled={submitting || isLockedOut || pin.length === 0}
              onClick={handleClear}
            >
              Clear
            </button>
            <button
              type="button"
              className="pin-lock-key"
              disabled={submitting || isLockedOut}
              onClick={() => appendDigit('0')}
            >
              0
            </button>
            <button
              type="button"
              className="pin-lock-key pin-lock-key-action"
              disabled={submitting || isLockedOut || pin.length === 0}
              onClick={handleBackspace}
              aria-label="Backspace"
              title="Backspace"
            >
              <Delete size={18} aria-hidden="true" />
            </button>
          </div>

          <button
            type="submit"
            className="btn btn-primary pin-lock-submit"
            disabled={submitting || isLockedOut || pin.trim().length === 0}
          >
            {submitting ? (
              <>
                <Loader2 size={16} className="spin" aria-hidden="true" />
                <span>Unlocking...</span>
              </>
            ) : isLockedOut ? (
              <span>Locked ({cooldownSecs}s)</span>
            ) : (
              <span>Unlock</span>
            )}
          </button>
        </form>
      </div>
    </div>
  );
}

export default PinLockScreen;
