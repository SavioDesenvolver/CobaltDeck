// Aplica o tema salvo antes da página pintar, para não piscar.
(function () {
  var theme = 'navy';
  try {
    var saved = localStorage.getItem('painel-theme');
    if (saved === 'navy' || saved === 'light' || saved === 'black') theme = saved;
  } catch (e) { /* armazenamento bloqueado: segue com o padrão */ }
  document.documentElement.setAttribute('data-theme', theme);
})();
