/*
 * Replaces wifi.c when building for QEMU, which has no Wi-Fi but emulates an
 * OpenCores Ethernet MAC.
 */
#include <stdio.h>
#include "driver/uart.h"
#include "esp_eth.h"
#include "esp_event.h"
#include "esp_log.h"
#include "esp_netif.h"
#include "freertos/FreeRTOS.h"
#include "freertos/event_groups.h"
#include "freertos/task.h"
#include "lwip/priv/tcp_priv.h"
#include "nvs_flash.h"
#include "sdkconfig.h"
#include "wifi.h"

static const char* TAG = "net_qemu";
static EventGroupHandle_t net_events;
#define CONNECTED_BIT BIT0

// Runs in the lwIP task, which owns the list of listening sockets
static esp_err_t check_listening(void* ctx) {
    for (struct tcp_pcb_listen* pcb = tcp_listen_pcbs.listen_pcbs; pcb != NULL; pcb = pcb->next) {
        if (pcb->local_port == CONFIG_ESP_TCP_SERVER_PORT) {
            return ESP_OK;
        }
    }
    return ESP_ERR_NOT_FOUND;
}

/*
 * Tells the simulator that the firmware can accept a client. Runs on the same
 * core as uart_rx_task with a lower priority, so it can't run in the middle of
 * the UART setup. Uses printf because ESP_LOG can drop messages.
 */
static void ready_task(void* pvParameters) {
    while (!uart_is_driver_installed(CONFIG_ESP_UART_PORT_NUM) ||
           esp_netif_tcpip_exec(check_listening, NULL) != ESP_OK) {
        vTaskDelay(1);
    }
    printf("SIM_READY\n");
    fflush(stdout);
    vTaskDelete(NULL);
}

static void got_ip_handler(void* arg, esp_event_base_t base, int32_t event_id, void* event_data) {
    ip_event_got_ip_t* event = (ip_event_got_ip_t*) event_data;
    ESP_LOGI(TAG, "got IP: " IPSTR, IP2STR(&event->ip_info.ip));
    xEventGroupSetBits(net_events, CONNECTED_BIT);
}

void wifi_init(WifiParams* params) {
    ESP_ERROR_CHECK(nvs_flash_init());

    net_events = xEventGroupCreate();

    ESP_ERROR_CHECK(esp_netif_init());
    ESP_ERROR_CHECK(esp_event_loop_create_default());
    esp_netif_config_t netif_cfg = ESP_NETIF_DEFAULT_ETH();
    esp_netif_t* netif = esp_netif_new(&netif_cfg);

    eth_mac_config_t mac_cfg = ETH_MAC_DEFAULT_CONFIG();
    eth_phy_config_t phy_cfg = ETH_PHY_DEFAULT_CONFIG();
    phy_cfg.autonego_timeout_ms = 100;
    esp_eth_config_t eth_cfg = ETH_DEFAULT_CONFIG(
        esp_eth_mac_new_openeth(&mac_cfg), esp_eth_phy_new_dp83848(&phy_cfg)
    );
    esp_eth_handle_t eth;
    ESP_ERROR_CHECK(esp_eth_driver_install(&eth_cfg, &eth));
    ESP_ERROR_CHECK(esp_netif_attach(netif, esp_eth_new_netif_glue(eth)));
    ESP_ERROR_CHECK(
        esp_event_handler_register(IP_EVENT, IP_EVENT_ETH_GOT_IP, &got_ip_handler, NULL)
    );
    ESP_ERROR_CHECK(esp_eth_start(eth));

    xEventGroupWaitBits(net_events, CONNECTED_BIT, pdFALSE, pdFALSE, portMAX_DELAY);

    xTaskCreatePinnedToCore(ready_task, "ready_task", 4096, NULL, 1, NULL, 1);
}
