import { serve } from './mixin-sdk.mjs';

serve({
  capabilities: ['ui.view@1', 'ui.action@1', 'host.log@1'],
  required: ['ui.view@1'],
  actions: ['hello'],
  defaults: { greeting: 'Hello, Mixin!' },
  handlers: {
    'ui.render': async ({ mixin, input }) => ({
      title: 'Hello Mixin',
      blocks: input.supported_blocks.includes('text')
        ? [{ type: 'text', body: mixin.option('greeting') }]
        : [],
    }),
    'action.run': async ({ mixin }) => {
      let logged = true;
      try {
        await mixin.app.log('info', 'plugin_log');
      } catch (error) {
        if (error?.code !== 'missing_capability') throw error;
        logged = false;
      }
      return { ok: true, message: mixin.option('greeting'), data: { logged } };
    },
  },
});
