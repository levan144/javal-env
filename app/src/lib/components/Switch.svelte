<script lang="ts">
  /**
   * An on/off switch. It shows `checked` as given: a click only asks for the
   * change, so the switch moves once the daemon has answered.
   */
  let {
    checked,
    label,
    onchange,
    disabled = false,
    title,
  }: {
    checked: boolean;
    label: string;
    onchange: (on: boolean) => void;
    disabled?: boolean;
    title?: string;
  } = $props();
</script>

<button
  type="button"
  role="switch"
  aria-checked={checked}
  aria-label={label}
  {title}
  {disabled}
  onclick={() => onchange(!checked)}
  class="relative h-6 w-[42px] shrink-0 rounded-full border transition-colors disabled:cursor-not-allowed disabled:opacity-40
    after:absolute after:top-0.5 after:left-0.5 after:size-[18px] after:rounded-full after:transition-transform
    {checked
    ? 'border-ok bg-ok after:translate-x-[18px] after:bg-panel'
    : 'border-line-2 bg-lift after:bg-soft'}"
></button>
