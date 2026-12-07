// Lite Wearable 应用入口（FA 模型）
// 生命周期极短：没有后台任务，退到后台即冻结；onShow 必须主动重同步。
export default {
  onCreate: function () {
    console.info('BrewPing Lite P1 probe created');
  },
  onDestroy: function () {
    console.info('BrewPing Lite P1 probe destroyed');
  }
};
