import { createApp } from 'vue'
import { createPinia } from 'pinia'
import App from './App.vue'
import router from './router'
import { vAutoWidth } from './directives/autoWidth'
import './style.css'

createApp(App).use(createPinia()).use(router).directive('auto-width', vAutoWidth).mount('#app')
