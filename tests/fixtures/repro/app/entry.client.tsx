import { greet } from '../lib/greet';
import './styles.css';

document.getElementById('root')!.textContent = greet('PledgeStack');
import('./orders/page').then((m) => console.log(m.default()));
