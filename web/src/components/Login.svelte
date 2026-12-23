<script lang="ts">
  import { ApiError } from '../lib/api';
  import { app, boot, signIn } from '../lib/state.svelte';
  import Logo from './Logo.svelte';

  let password = $state('');
  let remember = $state(false);
  let busy = $state(false);
  let problem = $state('');

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    busy = true;
    problem = '';
    try {
      await signIn(password, remember);
    } catch (error) {
      problem = error instanceof ApiError ? error.message : 'The server could not be reached.';
      password = '';
    } finally {
      busy = false;
    }
  }
</script>

<main>
  <div class="rings" aria-hidden="true"></div>
  <section class="card">
    <Logo size={64} />
    <h1>Athelion</h1>
    {#if app.auth === 'offline'}
      <p class="lede">The daemon is not answering.</p>
      <button class="btn primary" onclick={boot}>Try again</button>
    {:else}
      <p class="lede">Enter the password to open the console.</p>
      <form onsubmit={submit}>
        <label class="label" for="password">Password</label>
        <!-- svelte-ignore a11y_autofocus -->
        <input id="password" type="password" autocomplete="current-password" autofocus required bind:value={password} />
        <label class="remember">
          <input type="checkbox" bind:checked={remember} />
          <span>Keep me signed in <small>for up to 30 days without use; otherwise one hour</small></span>
        </label>
        <button class="btn primary" disabled={busy || !password}>{busy ? 'Checking…' : 'Sign in'}</button>
        {#if problem}<p class="problem" role="alert">{problem}</p>{/if}
      </form>
    {/if}
  </section>
</main>

<style>
  .remember {
    display: flex;
    align-items: baseline;
    gap: 0.55rem;
    margin: 0.2rem 0 0.4rem;
    font-size: 0.9rem;
    text-align: left;
    cursor: pointer;
  }
  .remember small {
    display: block;
    color: var(--ink-dim);
    font-size: 0.78rem;
  }
  main {
    position: relative;
    display: grid;
    place-items: center;
    height: 100%;
    padding: 1.5rem;
    overflow: hidden;
  }

  /* Concentric halos behind the card, echoing the mark. */
  .rings {
    position: absolute;
    width: 150vmax;
    aspect-ratio: 1;
    border-radius: 50%;
    background: repeating-radial-gradient(
      circle,
      transparent 0 5.2rem,
      color-mix(in srgb, var(--sun) 11%, transparent) 5.2rem calc(5.2rem + 1px)
    );
    mask-image: radial-gradient(circle, #000 0, transparent 58%);
    animation: drift 1.4s var(--ease) both;
  }

  .card {
    position: relative;
    display: grid;
    justify-items: center;
    gap: 0.4rem;
    width: min(22rem, 100%);
    animation: rise 0.7s var(--ease) 0.15s both;
  }

  h1 {
    margin: 0.6rem 0 0;
    font: 300 3rem/1 var(--font-display);
    letter-spacing: -0.03em;
  }

  .lede {
    margin: 0 0 1.4rem;
    color: var(--ink-dim);
  }

  form {
    display: grid;
    gap: 0.5rem;
    width: 100%;
  }

  input[type='checkbox'] {
    flex: none;
    width: 15px;
    height: 15px;
    margin: 0;
    accent-color: var(--sun);
    translate: 0 2px;
  }

  input:not([type='checkbox']) {
    height: 44px;
    padding: 0 0.9rem;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-sunk);
    font-size: 16px;
    letter-spacing: 0.12em;
  }

  input:not([type='checkbox']):focus {
    outline: none;
    border-color: var(--sun);
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--sun) 22%, transparent);
  }

  form .btn {
    justify-content: center;
    height: 44px;
    margin-top: 0.5rem;
  }

  .problem {
    margin: 0.4rem 0 0;
    color: var(--err);
    text-align: center;
  }

  @keyframes rise {
    from {
      opacity: 0;
      transform: translateY(14px);
    }
  }

  @keyframes drift {
    from {
      opacity: 0;
      transform: scale(0.9);
    }
  }
</style>
