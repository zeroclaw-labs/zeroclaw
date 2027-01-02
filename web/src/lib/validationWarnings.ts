import { optionalTranslation } from './i18n';
import type { ValidationWarning } from './api';

const WARNING_KEY_PREFIX = 'validation_warning.';

export function validationWarningMessage(warning: ValidationWarning): string {
  const key = `${WARNING_KEY_PREFIX}${warning.code}`;
  return optionalTranslation(key) ?? warning.message;
}
